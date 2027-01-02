package studio.conspect.cast.tv.live.media

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.SystemClock
import android.os.HandlerThread
import android.graphics.ImageFormat
import android.media.Image
import studio.conspect.cast.tv.iso.camera.copyPlane
import studio.conspect.cast.tv.iso.camera.resamplePlane

/**
 * Where a picture source delivers frames (#1070 (b)): the live encoder, or the rig's fan-out to the live and ISO
 * encoders. Same contract as [LiveVideoEncoder.offer] / [LiveVideoEncoder.offerFilled].
 */
internal interface FrameSink {
    fun offer(image: Image, active: () -> Boolean): Boolean
    fun offerFilled(timestampNs: Long, active: () -> Boolean, waitMs: Long = 16, fill: (Array<Image.Plane>) -> Unit): Boolean
}

/** One encoded unit for the network, stamped on the session clock (µs). */
internal class EncodedUnit(val payload: ByteArray, val ptsUs: Long, val key: Boolean)

/** Encoder configuration chosen for live (not ISO). Pure data so the choice is testable. */
internal data class LiveVideoConfig(val width: Int, val height: Int, val fps: Int, val bitrateBps: Int,
    val iFrameIntervalS: Int = 1) {
    init {
        require(width in 160..1920 && height in 120..1088) { "ingest caps coded size at 1920x1088" }
        require(fps in 1..60 && bitrateBps > 0)
        require(iFrameIntervalS in 1..2) { "IDR at most every 2 s" }
        require(width % 2 == 0 && height % 2 == 0)
    }
}

/**
 * Pick the hardware AVC encoder for live: hardware first (API 29 `isHardwareAccelerated`, else the platform's
 * non-"OMX.google"/"c2.android" names), one that accepts the size and rate. Returns null when none can.
 */
internal fun pickAvcEncoder(cfg: LiveVideoConfig): String? {
    val infos = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter { info ->
        info.isEncoder && info.supportedTypes.any { it.equals(MediaFormat.MIMETYPE_VIDEO_AVC, true) }
    }
    fun hardware(i: MediaCodecInfo) = if (Build.VERSION.SDK_INT >= 29) i.isHardwareAccelerated
        else !i.name.startsWith("OMX.google.") && !i.name.startsWith("c2.android.")
    return infos.sortedByDescending(::hardware).firstOrNull { info ->
        runCatching {
            val v = info.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC).videoCapabilities
            v?.areSizeAndRateSupported(cfg.width, cfg.height, cfg.fps.toDouble()) == true
        }.getOrDefault(false)
    }?.name
}

/** How many instances of the encoder [pickAvcEncoder] chooses for [cfg] can run at once (1 when unknown). */
internal fun encoderInstances(cfg: LiveVideoConfig): Int = runCatching {
    val name = pickAvcEncoder(cfg) ?: return 1
    MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.first { it.name == name }
        .getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC).maxSupportedInstances
}.getOrDefault(1)

/**
 * Hardware H.264 for live (#1070 slice 2). Input is the borrowed YUV image from the dedicated, continuously drained
 * live adapter ([studio.conspect.cast.tv.iso.camera.LocalLiveVideo] + FrameHandoff): the camera never writes into a
 * codec or network-backed surface. [offer] never waits: with no free codec input the frame is dropped (bounded
 * queues drop, never grow). Baseline profile (no B-frames), IDR every [LiveVideoConfig.iFrameIntervalS] s and on
 * request, output re-packed by [AnnexBPacketizer] so every IDR carries SPS/PPS. The rig can change bitrate
 * through [setBitrate] without restarting the encoder.
 *
 * Timestamps: [stamp] maps the image's sensor time (ns) onto the session clock; null drops the frame.
 */
internal class LiveVideoEncoder(
    /** Size, rate and starting bitrate this encoder was built with (a bitrate change in place does not change it). */
    val cfg: LiveVideoConfig,
    private val stamp: (Long) -> Long?,
    private val sink: (EncodedUnit) -> Unit,
    private val onError: (Exception) -> Unit,
    /**
     * GL path (lead, #1070 GL outline): the encoder takes frames from its own input Surface, drawn by the fan-out's
     * paced render thread, instead of YUV images. The encoder converts RGB to YUV itself by its KEY_COLOR_* tags
     * (BT.709 limited for live), so no range step is made in the shader. Off by default: the YUV path stays the
     * fallback until the GL path passes the emulator legs.
     */
    private val surfaceInput: Boolean = false,
) : FrameSink {
    private val thread = HandlerThread("live-video-enc").apply { start() }
    /** The encoder's input Surface in GL mode (null in YUV mode). */
    val inputSurface: android.view.Surface?
    /** The worst stall of this encoder: longest draw into it, or longest gap between its outputs (the trial's measure). */
    val stalls = StallMeter()
    /** Fault boundary: every codec callback and post runs guarded; a throw is this encoder failing (the rig rebuilds it). */
    private val handler: Handler = GuardedHandler(thread.looper, "video-encoder") { e -> if (!released) onError(e) }
    private val packetizer = AnnexBPacketizer()
    private val codec: MediaCodec
    private val freeInputs = java.util.concurrent.LinkedBlockingQueue<Int>()
    @Volatile private var released = false
    /** The encoder's SPS/PPS as an avcC, once reported (the AVC1 alternative format needs it before publishing). */
    @Volatile var avcC: ByteArray? = null
        private set
    @Volatile var frames = 0L
        private set
    @Volatile var dropped = 0L
        private set
    /** Of [dropped]: frames refused because the encoder had no free input (it is slower than the camera). */
    @Volatile var droppedBusy = 0L
        private set
    /** Queue time of each input by pts, to measure the encoder's own latency (input queued → output ready). */
    private val queuedAt = java.util.concurrent.ConcurrentHashMap<Long, Long>()
    /** Largest encode latency (ms) since the last [takeEncodeMaxMs]. */
    private val encodeMaxMs = java.util.concurrent.atomic.AtomicLong(0)
    fun takeEncodeMaxMs(): Long = encodeMaxMs.getAndSet(0)
    /** The encoder chosen (for diagnostics: a software encoder on an emulator is much slower than a phone's). */
    val encoderName: String get() = runCatching { codec.name }.getOrDefault("?")

    init {
        codec = try {
            val name = pickAvcEncoder(cfg)
            if (name != null) MediaCodec.createByCodecName(name) else MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        } catch (failure: Throwable) {
            thread.quitSafely()
            throw failure
        }
        var surface: android.view.Surface? = null
        try {
            configureVideo()
            surface = if (surfaceInput) codec.createInputSurface() else null
            inputSurface = surface
            codec.start()
        } catch (failure: Throwable) {
            released = true
            runCatching { codec.release() }
            runCatching { surface?.release() }
            thread.quitSafely()
            throw failure
        }
    }

    private fun configureVideo() {
        android.util.Log.i("LiveCamera", "encoder ${codec.name} ${cfg.width}x${cfg.height}@${cfg.fps} software=${codecIsSoftware(codec)}")
        fun format(strict: Boolean) = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, cfg.width, cfg.height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, if (surfaceInput) MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface
                else MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible)
            if (surfaceInput && Build.VERSION.SDK_INT >= 24) {
                setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
                setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
                setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO)
            }
            setInteger(MediaFormat.KEY_BIT_RATE, cfg.bitrateBps)
            setInteger(MediaFormat.KEY_FRAME_RATE, cfg.fps)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, cfg.iFrameIntervalS)
            if (strict) {
                setInteger(MediaFormat.KEY_PROFILE, MediaCodecInfo.CodecProfileLevel.AVCProfileBaseline)
                setInteger(MediaFormat.KEY_LEVEL, MediaCodecInfo.CodecProfileLevel.AVCLevel41)
                setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
            }
            if (Build.VERSION.SDK_INT >= 29) setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
            if (Build.VERSION.SDK_INT >= 30) setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
        }
        codec.setCallback(guarded("video-encoder", { e -> if (!released) onError(e) }, Callback()), handler)
        try {
            codec.configure(format(strict = true), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        } catch (e: Exception) {
            // Some encoders reject CBR or an explicit profile/level: retry with the encoder's defaults.
            codec.reset()
            codec.setCallback(guarded("video-encoder", { e -> if (!released) onError(e) }, Callback()), handler)
            codec.configure(format(strict = false), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        }
    }

    /** Consumer thread. Borrow [image] only until return. False = dropped (no free input, wrong shape, stopped). */
    override fun offer(image: Image, active: () -> Boolean): Boolean =
        guard("video-encoder.offer", { e -> if (!released) onError(e) }) { offerImage(image, active) } ?: false

    private fun offerImage(image: Image, active: () -> Boolean): Boolean {
        // The camera runs at the session's capture size; a live step down is a smaller encoder fed by subsampling.
        // A camera that cannot give the sent size (the other camera after a switch) is resampled up: the sent size
        // and the encoder stay (lead, #1070).
        if (image.format != ImageFormat.YUV_420_888 || image.width < 2 || image.height < 2) {
            dropped++; return false
        }
        if (!rateAllows(image.timestamp)) return false
        val src = image.planes
        if (image.width != cfg.width || image.height != cfg.height) {
            return submitFilled(image.timestamp, active, 0, null) { dst ->
                for (i in 0..2) {
                    val d = if (i == 0) 1 else 2
                    resamplePlane(src[i].buffer, src[i].rowStride, src[i].pixelStride, image.width / d, image.height / d,
                        dst[i].buffer, dst[i].rowStride, dst[i].pixelStride, cfg.width / d, cfg.height / d)
                }
            }
        }
        // Never waits: [image] is a camera buffer. Holding it could starve the capture request that also feeds the ISO
        // recorder (Camera2 stalls a request when one of its streams has no free buffer). A busy encoder drops it.
        return submitFilled(image.timestamp, active, 0, null) { dst ->
            for (i in 0..2) {
                val d = if (i == 0) 1 else 2
                copyPlane(src[i].buffer, src[i].rowStride, src[i].pixelStride,
                    dst[i].buffer, dst[i].rowStride, dst[i].pixelStride, cfg.width / d, cfg.height / d)
            }
        }
    }

    /** As [offer], with the caller filling the codec's YUV planes (a synthetic source in instrumented tests). */
    /** Frames offered by the camera (taken or refused). */
    @Volatile var offered = 0L
        private set

    /**
     * [waitMs]: how long the caller's thread may wait for a free encoder input before the frame is dropped. Only a
     * caller that owns its frame (a copy, a synthetic source) may wait; the default is half a frame period. Audio has
     * its own encoder and threads, so no wait here can delay it.
     */
    /** A live step at a lower frame rate than the camera's: frames closer than 80 % of the period are skipped. */
    private var lastTakenNs = Long.MIN_VALUE
    private fun rateAllows(ns: Long): Boolean {
        val min = 800_000_000L / cfg.fps
        if (lastTakenNs != Long.MIN_VALUE && ns - lastTakenNs in 0 until min) return false
        lastTakenNs = ns
        return true
    }

    override fun offerFilled(timestampNs: Long, active: () -> Boolean, waitMs: Long,
                    fill: (Array<Image.Plane>) -> Unit): Boolean =
        submitFilled(timestampNs, active, waitMs, pressure, fill)

    private fun submitFilled(timestampNs: Long, active: () -> Boolean, waitMs: Long, trace: InputPressure?,
                             fill: (Array<Image.Plane>) -> Unit): Boolean =
        guard("video-encoder.offer", { e -> if (!released) onError(e) }) { offerFilledUnguarded(timestampNs, active, waitMs, trace, fill) } ?: false

    /** The camera thread writes into the codec's input image; the codec is released only after it has left. */
    private val inputUsers = UseGate()

    private fun offerFilledUnguarded(timestampNs: Long, active: () -> Boolean, waitMs: Long, trace: InputPressure?,
                    fill: (Array<Image.Plane>) -> Unit): Boolean =
        inputUsers.use(false) { offerFilledInside(timestampNs, active, waitMs, trace, fill) }

    private val pressure = InputPressure()

    private fun offerFilledInside(timestampNs: Long, active: () -> Boolean, waitMs: Long, trace: InputPressure?,
                    fill: (Array<Image.Plane>) -> Unit): Boolean {
        if (released || inputSurface != null) return false   // GL mode: frames come through the input Surface
        offered++
        val pts = stamp(timestampNs) ?: run { dropped++; return false }
        // A brief encoder stall is absorbed by waiting up to [waitMs] on the caller's own thread (never a camera
        // buffer, see [offer]); a slower encoder still drops.
        val st = MediaStages.frames
        val t0 = System.nanoTime()
        val sample = trace?.arrived(t0, pts) ?: -1
        var measured = false
        var queuedInput = false
        try {
        val index = freeInputs.poll() ?: (if (waitMs > 0) freeInputs.poll(waitMs, java.util.concurrent.TimeUnit.MILLISECONDS) else null)
            ?: run { dropped++; droppedBusy++; st.tick("live_no_input"); measured = true; return false }
        st.add("live_wait", System.nanoTime() - t0)
        try {
            val t1 = System.nanoTime()
            val target = codec.getInputImage(index) ?: run { freeInputs.add(index); dropped++; return false }
            val t2 = System.nanoTime(); st.add("live_get", t2 - t1)
            fill(target.planes)
            val t3 = System.nanoTime(); st.add("live_copy", t3 - t2)
            // Consent is checked again after the copy and before the frame enters the encoder.
            if (!active() || released) { freeInputs.add(index); return false }
            if (queuedAt.size < 64) queuedAt[pts] = SystemClock.elapsedRealtime()
            codec.queueInputBuffer(index, 0, cfg.width * cfg.height * 3 / 2, pts, 0)
            val queued = System.nanoTime()
            st.add("live_queue", queued - t3)
            measured = true; queuedInput = true
            return true
        } catch (e: IllegalStateException) {
            if (!released) onError(e)
            return false
        }
        } finally {
            if (sample >= 0) trace?.finish(sample, System.nanoTime(), queuedInput, measured)
        }
    }

    fun setBitrate(bps: Int) = handler.post {
        if (!released) runCatching { codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, bps) }) }
    }

    /** Ask for an IDR now (after a redial: the new session must start at a keyframe). */
    fun requestKeyframe() = handler.post {
        if (!released) runCatching { codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) }) }
        packetizer.reset()
    }

    private inner class Callback : MediaCodec.Callback() {
        override fun onInputBufferAvailable(c: MediaCodec, index: Int) { freeInputs.add(index) }
        override fun onOutputBufferAvailable(c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
            try {
                val buf = c.getOutputBuffer(index)
                if (buf != null && info.size > 0) {
                    val bytes = ByteArray(info.size)
                    buf.position(info.offset); buf.get(bytes)
                    if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) { packetizer.config(bytes); avcC = packetizer.avcC() }
                    else packetizer.frame(bytes)?.let { unit ->
                        if (avcC == null) avcC = packetizer.avcC()
                        packetizer.sent(unit)
                        frames++
                        stalls.output(System.nanoTime())
                        // GL mode: the picture time is the pacer's slot time on the camera clock (ns, set with
                        // eglPresentationTimeANDROID); it goes onto the session clock here, as offer() does in YUV mode.
                        val pts = if (inputSurface == null) info.presentationTimeUs else stamp(info.presentationTimeUs * 1000)
                        if (pts != null) sink(EncodedUnit(unit.payload, pts, unit.keyframe)) else dropped++
                    }
                }
                if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) queuedAt.remove(info.presentationTimeUs)?.let { t ->
                    encodeMaxMs.accumulateAndGet(SystemClock.elapsedRealtime() - t, ::maxOf)
                }
                MediaStages.frames.drainIfOrphaned(MediaStages::orphanLine)
                c.releaseOutputBuffer(index, false)
            } catch (e: Throwable) { if (!released) onError(e.asException("video-encoder")) }
        }
        override fun onError(c: MediaCodec, e: MediaCodec.CodecException) { if (!released) onError(e) }
        override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) {
            // Some encoders report SPS/PPS here instead of in a CODEC_CONFIG buffer.
            val sps = format.getByteBuffer("csd-0"); val pps = format.getByteBuffer("csd-1")
            if (sps != null && pps != null) {
                val a = ByteArray(sps.remaining()).also { sps.duplicate().get(it) }
                val b = ByteArray(pps.remaining()).also { pps.duplicate().get(it) }
                packetizer.config(a + b)
                avcC = packetizer.avcC()
            }
        }
    }

    /**
     * Any thread. The codec stops on its own thread once no caller is inside [offerFilled] (the camera thread may be
     * mid-copy into an input image whose memory the stop unmaps: run 51959080246's native crash).
     */
    fun release() {
        if (released) return
        released = true
        inputUsers.close {
            handler.post {
                runCatching { codec.stop() }; runCatching { codec.release() }
                runCatching { inputSurface?.release() }
                pressure.flush(System.nanoTime(), MediaStages::orphanLine)
                thread.quitSafely()
            }
        }
    }
}

/**
 * AAC-LC 48 kHz mono for the live mic (#1070 slice 2). Opus is not used: MediaCodec has an Opus encoder only from
 * API 29 and the ingest takes both. PCM comes in 1024-sample blocks with their session-clock stamp; output AUs are
 * raw (no ADTS) and the AudioSpecificConfig is [asc] once the encoder reports it.
 */
internal class LiveAudioEncoder(
    private val bitrateBps: Int,
    private val sink: (EncodedUnit) -> Unit,
    private val onConfig: (ByteArray) -> Unit,
    private val onError: (Exception) -> Unit,
) {
    companion object { const val RATE = 48_000; const val BLOCK = 1024 }
    // Audio priority, and never shared with video or UI work: a busy device must cost picture, not sound (#1070).
    private val thread = HandlerThread("live-audio-enc", android.os.Process.THREAD_PRIORITY_URGENT_AUDIO).apply { start() }
    /** Fault boundary: every codec callback and post runs guarded; a throw is this encoder failing (the rig rebuilds it). */
    private val handler: Handler = GuardedHandler(thread.looper, "audio-encoder") { e -> if (!released) onError(e) }
    private val codec: MediaCodec
    private val freeInputs = ArrayDeque<Int>()
    private val pending = ArrayDeque<Pair<ShortArray, Long>>()
    @Volatile private var released = false
    @Volatile var asc: ByteArray? = null
        private set

    init {
        codec = try {
            MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_AAC)
        } catch (failure: Throwable) {
            thread.quitSafely()
            throw failure
        }
        try {
            configureAudio()
            codec.start()
        } catch (failure: Throwable) {
            released = true
            runCatching { codec.release() }
            thread.quitSafely()
            throw failure
        }
    }

    private fun configureAudio() {
        val f = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_AAC, RATE, 1)
        f.setInteger(MediaFormat.KEY_AAC_PROFILE, MediaCodecInfo.CodecProfileLevel.AACObjectLC)
        f.setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps)
        f.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, BLOCK * 2 * 2)
        codec.setCallback(guarded("audio-encoder", { e -> if (!released) onError(e) }, object : MediaCodec.Callback() {
            override fun onInputBufferAvailable(c: MediaCodec, index: Int) { freeInputs.addLast(index); feed() }
            override fun onOutputBufferAvailable(c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
                try {
                    val buf = c.getOutputBuffer(index)
                    if (buf != null && info.size > 0) {
                        val bytes = ByteArray(info.size)
                        buf.position(info.offset); buf.get(bytes)
                        if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) { asc = bytes; onConfig(bytes) }
                        else sink(EncodedUnit(bytes, info.presentationTimeUs, false))
                    }
                    c.releaseOutputBuffer(index, false)
                } catch (e: Throwable) { if (!released) onError(e.asException("audio-encoder")) }
            }
            override fun onError(c: MediaCodec, e: MediaCodec.CodecException) { if (!released) onError(e) }
            override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) {
                format.getByteBuffer("csd-0")?.let { b ->
                    val bytes = ByteArray(b.remaining()).also { b.duplicate().get(it) }
                    if (asc == null) { asc = bytes; onConfig(bytes) }
                }
            }
        }), handler)
        codec.configure(f, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
    }

    /** One block of mono PCM16 stamped on the session clock. Bounded: older blocks are dropped first. */
    fun push(pcm: ShortArray, ptsUs: Long) = handler.post {
        if (released) return@post
        if (pending.size >= 16) pending.removeFirst()
        pending.addLast(pcm to ptsUs)
        feed()
    }

    private fun feed() {
        while (freeInputs.isNotEmpty() && pending.isNotEmpty()) {
            val (pcm, pts) = pending.removeFirst()
            val index = freeInputs.removeFirst()
            try {
                val buf = checkNotNull(codec.getInputBuffer(index))
                buf.clear()
                val n = minOf(pcm.size, buf.capacity() / 2)
                buf.asShortBuffer().put(pcm, 0, n)
                codec.queueInputBuffer(index, 0, n * 2, pts, 0)
            } catch (e: Exception) { onError(e); return }
        }
    }

    fun release() {
        if (released) return
        released = true
        handler.post {
            runCatching { codec.stop() }; runCatching { codec.release() }
            thread.quitSafely()
        }
    }
}
