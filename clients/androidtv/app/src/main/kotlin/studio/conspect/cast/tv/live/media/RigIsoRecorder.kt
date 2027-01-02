package studio.conspect.cast.tv.live.media

import android.graphics.ImageFormat
import android.media.Image
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Handler
import android.os.HandlerThread
import studio.conspect.cast.tv.iso.store.FragmentedIsoWriter
import studio.conspect.cast.tv.iso.IsoCapacity
import studio.conspect.cast.tv.iso.camera.copyPlane
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

/**
 * The ISO recording inside the live rig (#1070 (b)): its own AVC encoder at its own size and bitrate
 * ([IsoCapacity.VIDEO_BITS]) and its own AAC encoder, muxed into one MP4 on this phone. It shares only the camera
 * frames and mic blocks with live; live step-downs, reconnects, renewals, mute for live and held states never touch
 * it (the rig replaces only the live encoder). Not a network path: nothing here is ever sent.
 *
 * Threads: frames and PCM come in on the source threads, never waiting (a busy encoder drops, counted); both codecs
 * run on one "rig-iso" thread. The file is a durable fragmented MP4 ([FragmentedIsoWriter]) written on its own
 * "rig-iso-file" thread, which also fsyncs each ~1 s fragment, so a slow disk never stalls an encoder callback; its
 * queue is bounded (overflow drops, counted, and fails the take as incomplete). An abrupt end (kill, crash, flat
 * battery) leaves every fsynced fragment; the store cuts the torn tail at recovery. No 4 GB limit on any Android.
 * [finish] ends both streams (EOS), waits for the encoders to drain, and closes the file.
 * A chosen mic that never delivers does not lose the picture: silence is recorded ([IsoSilenceFill]) and the take is
 * reported as having lost sound.
 */
internal class RigIsoRecorder(
    private val file: File,
    private val width: Int,
    private val height: Int,
    private val fps: Int,
    /** The person's microphone opt-in for this take: no mic, no audio track (and the store name says so). */
    private val microphone: Boolean,
    rotationDegrees: Int,
    /** Capture ns → stamp µs (the rig's session clock, one track), or null to drop. Called on the frame thread. */
    private val stamp: (Long) -> Long?,
    private val onError: (Exception) -> Unit,
    private val videoBits: Int = IsoCapacity.VIDEO_BITS,
    private val audioBits: Int = IsoCapacity.AUDIO_BITS,
    /** Session wall-clock start of the capture, stored in the file for alignment with the live recording. */
    private val captureStartUnixMs: Long = System.currentTimeMillis(),
    /**
     * GL path (lead, #1070 GL outline): pictures come through [inputSurface], drawn by the fan-out's paced ISO
     * stream at the pacer's slot times (camera clock, ns), and are stamped onto the session clock as they come out.
     * Off by default: the YUV path stays the fallback until the GL path passes the emulator legs.
     */
    surfaceInput: Boolean = false,
    private val hooks: RigIsoRecorderHooks = object : RigIsoRecorderHooks {},
) {
    /** The encoder's input Surface in GL mode (null in YUV mode). */
    val inputSurface: android.view.Surface?
    /** The ISO encoder's worst stall: longest draw into it or longest gap between its outputs (the trial's measure). */
    val stalls = StallMeter()
    private val thread: HandlerThread
    /** Fault boundary: a throw on an ISO thread fails the take (closed as incomplete), never live or the process. */
    private val handler: Handler
    private val video: MediaCodec
    private val audio: MediaCodec?
    /** The ISO's sound on its own thread at audio priority (lead, run 9e82f26c: a 171 ms hole in the ISO sound while
     *  the software video encoder took up to 949 ms; picture work must never starve the mic's queue). */
    private val audioThread: HandlerThread
    private val audioHandler: Handler
    /** Output side shared by both encoders' threads: the file's open state, the early queue, the counters. */
    private val mux = Any()
    private val fileThread: HandlerThread
    private val fileHandler: Handler
    /** File thread only. */
    private var writer: FragmentedIsoWriter? = null
    private val queuedBytes = java.util.concurrent.atomic.AtomicLong()
    private val rotation = rotationDegrees
    private var videoFormat: MediaFormat? = null
    private var audioFormat: MediaFormat? = null
    private val freeVideo = LinkedBlockingQueue<Int>()
    /** Queue time per video pts, for the encoder's own latency (input queued to output out): [MediaStages]. */
    private val queuedNs = HashMap<Long, Long>()
    private val pendingPcm = IsoPcmQueue<Pair<ShortArray, Long>>()
    private val mic = IsoMicContinuity()
    @Volatile private var firstPictureUs: Long? = null
    private val silence = IsoSilenceFill()
    private val audioDrain = IsoAudioDrain(pendingPcm, ::queueAudioBlock, ::endAudio) {
        silence.next()?.let { ShortArray(LiveAudioEncoder.BLOCK) to it }
    }
    /** Under [mux]: the file is closing, so a late format must not open a writer. */
    private var fileSealed = false
    private var videoTrack = -1
    private var audioTrack = -1
    private var muxing = false
    /** Samples that arrived before the file could open (both formats known): bounded, then dropped and counted. */
    private val early = IsoStartupSamples<Triple<Boolean, ByteArray, MediaCodec.BufferInfo>>()
    val aacDropped: Long get() = early.audioDropped
    val startupComplete: Boolean get() = early.complete
    val soundLost: Boolean get() = pcmDropped > 0 || early.soundLost || silence.used || mic.lost
    private var lastAudioUs = -1L
    /** Linearizes PCM post admission with finish's barrier post. */
    private val pcmAdmission = Any()
    @Volatile private var accepting = true
    @Volatile private var failed = false
    private val videoDone = CountDownLatch(1)
    private val audioDone = CountDownLatch(if (microphone) 1 else 0)

    @Volatile var framesIn = 0L
        private set
    /** Frames refused because the ISO encoder had no free input (it is slower than the camera). */
    @Volatile var framesDropped = 0L
        private set
    @Volatile var videoSamples = 0L
        private set
    @Volatile var audioSamples = 0L
        private set
    /** Mic blocks offered, dropped from the ISO's own queue (full: the AAC encoder had no free input), and the
     *  largest gap between consecutive blocks' stamps beyond one block (a hole before the ISO: the mic itself). */
    @Volatile var pcmIn = 0L
        private set
    @Volatile var pcmDropped = 0L
        private set
    @Volatile var pcmGapMaxUs = 0L
        private set
    private var lastPcmEndUs = Long.MIN_VALUE
    @Volatile var bytes = 0L
        private set
    /** Capacity observation for the same backing filesystem as [file]. */
    val storageFreeBytes: Long get() = file.parentFile?.usableSpace ?: file.usableSpace
    /** Samples dropped because the file thread fell more than [MAX_QUEUED] bytes behind (a stalled disk). */
    @Volatile var fileDrops = 0L
        private set
    /** The file's length on disk (grows by one fragment a second while recording). */
    val fileBytes: Long get() = file.length()
    /** Samples the file thread has taken into the writer (progress between fragments). */
    @Volatile var written = 0L
        private set
    @Volatile var pictureGap = false
        private set
    @Volatile private var lastEncodedPictureMs: Long? = null
    /** Picture time of the last keyframe out of the encoder, and of the last sync-frame request. */
    private var lastKeyUs = Long.MIN_VALUE
    private var syncAskedUs = Long.MIN_VALUE
    /** Fragments written and fsynced. */
    @Volatile var fragments = 0
        private set

    init {
        require(width % 2 == 0 && height % 2 == 0 && fps in 1..60)
        // Nothing owns a recorder that failed to construct, so finish() never runs: give back each step here.
        val rollback = RigIsoRecorderRollback(hooks)
        try {
            thread = rollback.own("video-thread", HandlerThread("rig-iso").apply { start() }) { it.quitSafely() }
            handler = GuardedHandler(thread.looper, "iso") { e -> fail(e) }
            audioThread = rollback.own("audio-thread",
                HandlerThread("rig-iso-audio", android.os.Process.THREAD_PRIORITY_URGENT_AUDIO).apply { start() }) { it.quitSafely() }
            audioHandler = GuardedHandler(audioThread.looper, "iso-audio") { e -> fail(e) }
            val disk = HandlerThread("rig-iso-file").apply { start() }
            fileThread = disk
            fileHandler = GuardedHandler(disk.looper, "iso-file") { e -> handler.post { fail(e) } }
            rollback.own("file-thread", disk) {
                // A started video encoder may already have opened the file.
                fileHandler.post { writer?.abandon(); writer = null }
                it.quitSafely()
            }
            val cfg = LiveVideoConfig(width, height, fps, videoBits)
            val name = pickAvcEncoder(cfg)
            video = rollback.own("video-codec",
                if (name != null) MediaCodec.createByCodecName(name) else MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC),
            ) { it.release() }
            video.setCallback(guarded("iso", ::fail, VideoCallback()), handler)
            // Which encoder (lead: is the emulator's ISO encoder software?). A codec name, no ids.
            android.util.Log.i("LiveIso", "encoder ${video.name} ${width}x$height@$fps software=${codecIsSoftware(video)}")
            fun videoFormat(cbr: Boolean) = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, if (surfaceInput) MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface
                    else MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible)
                if (surfaceInput && android.os.Build.VERSION.SDK_INT >= 24) {
                    setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
                    setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
                    setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO)
                }
                setInteger(MediaFormat.KEY_BIT_RATE, videoBits)
                // Run 51890651300: without a mode the emulator's encoder wrote ~32 Mb/s for a 5 Mb/s take, and the
                // free-time line (budgeted at 5 Mb/s) would promise six times too much. CBR where the encoder takes it.
                if (cbr) setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
                setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
            }
            try { video.configure(videoFormat(cbr = true), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE) }
            catch (e: Exception) {
                // An encoder that rejects CBR: its default mode (the rate is then reported, never assumed).
                video.reset()
                video.setCallback(guarded("iso", ::fail, VideoCallback()), handler)
                video.configure(videoFormat(cbr = false), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            }
            audio = if (microphone) rollback.own("audio-codec",
                MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_AAC)) { it.release() }.also { a ->
                a.setCallback(guarded("iso", ::fail, AudioCallback()), audioHandler)
                a.configure(MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_AAC, LiveAudioEncoder.RATE, 1).apply {
                    setInteger(MediaFormat.KEY_AAC_PROFILE, MediaCodecInfo.CodecProfileLevel.AACObjectLC)
                    setInteger(MediaFormat.KEY_BIT_RATE, audioBits)
                    setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, LiveAudioEncoder.BLOCK * 2 * 2)
                }, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            } else null
            inputSurface = if (surfaceInput) rollback.own("input-surface", video.createInputSurface()) { s: android.view.Surface -> s.release() } else null
            video.start()
            hooks.acquired("video-started")
            audio?.start()
            if (audio != null) hooks.acquired("audio-started")
        } catch (e: Throwable) {
            // The constructor's throw is the report: late codec callbacks must neither take input nor call onError.
            accepting = false
            synchronized(this) { failed = true }
            rollback.unwind(e)
            throw e
        }
    }

    /** Camera thread. Borrow [image] only until return; never waits (a camera buffer must not be held). */
    fun offerImage(image: Image): Boolean = guard("iso.offer", ::fail) { offerImageUnguarded(image) } ?: false

    private fun offerImageUnguarded(image: Image): Boolean {
        if (image.format != ImageFormat.YUV_420_888 || image.width < 2 || image.height < 2) {
            framesDropped++; return false
        }
        val src = image.planes
        val same = image.width == width && image.height == height
        return offerFilledUnguarded(image.timestamp, waitMs = 0) { dst ->
            for (i in 0..2) {
                val d = if (i == 0) 1 else 2
                if (same) copyPlane(src[i].buffer, src[i].rowStride, src[i].pixelStride, dst[i].buffer, dst[i].rowStride, dst[i].pixelStride,
                    width / d, height / d)
                else studio.conspect.cast.tv.iso.camera.resamplePlane(src[i].buffer, src[i].rowStride, src[i].pixelStride,
                    image.width / d, image.height / d, dst[i].buffer, dst[i].rowStride, dst[i].pixelStride, width / d, height / d)
            }
        }
    }

    /** As [offerImage] with the caller filling the planes (a synthetic source). */
    fun offerFilled(timestampNs: Long, waitMs: Long = 500L / fps, fill: (Array<Image.Plane>) -> Unit): Boolean =
        guard("iso.offer", ::fail) { offerFilledUnguarded(timestampNs, waitMs, fill) } ?: false

    /** The camera thread writes into the video codec's input image; the codec stops only after it has left. */
    private val inputUsers = UseGate()

    private fun offerFilledUnguarded(timestampNs: Long, waitMs: Long, fill: (Array<Image.Plane>) -> Unit): Boolean =
        inputUsers.use(false) { offerFilledInside(timestampNs, waitMs, fill) }

    private val pressure = IsoInputPressure(1_500_000L / fps)
    fun flushPressure() = pressure.flush { android.util.Log.i("RigIso", it) }

    private fun offerFilledInside(timestampNs: Long, waitMs: Long, fill: (Array<Image.Plane>) -> Unit): Boolean {
        if (!accepting || failed || inputSurface != null) return false
        framesIn++
        val pts = stamp(timestampNs) ?: run { framesDropped++; return false }
        val st = MediaStages.frames
        val t0 = System.nanoTime()
        val index = freeVideo.poll() ?: (if (waitMs > 0) freeVideo.poll(waitMs, TimeUnit.MILLISECONDS) else null)
            ?: run {
                framesDropped++; st.tick("iso_no_input")
                pressure.record(pts, (System.nanoTime() - t0) / 1_000, queued = false)
                return false
            }
        st.add("iso_wait", System.nanoTime() - t0)
        return try {
            val t1 = System.nanoTime()
            val target = video.getInputImage(index) ?: run { freeVideo.add(index); framesDropped++; return false }
            val t2 = System.nanoTime(); st.add("iso_get", t2 - t1)
            fill(target.planes)
            val t3 = System.nanoTime(); st.add("iso_copy", t3 - t2)
            if (!accepting) { freeVideo.add(index); return false }
            video.queueInputBuffer(index, 0, width * height * 3 / 2, pts, 0)
            val t4 = System.nanoTime(); st.add("iso_queue", t4 - t3)
            pressure.record(pts, (t4 - t0) / 1_000, queued = true)
            // In the encoder now (queued, not yet out): the depth before this frame, as a duration-free sample.
            synchronized(queuedNs) { st.add("iso_depth", queuedNs.size * 1_000_000L); if (queuedNs.size < 64) queuedNs[pts] = t4 }
            true
        } catch (e: IllegalStateException) { fail(e); false }
    }

    fun micFailed() = synchronized(pcmAdmission) {
        if (audio != null && accepting) mic.failed()
    }

    /** Mic thread. One 1024-sample block on the session clock. Bounded: the oldest is dropped first. */
    fun pushPcm(pcm: ShortArray, ptsUs: Long) { guard("iso.pcm", ::fail) { pushPcmUnguarded(pcm, ptsUs) } }

    private fun pushPcmUnguarded(pcm: ShortArray, ptsUs: Long) {
        if (audio == null) return
        synchronized(pcmAdmission) {
            if (!accepting) return
            // Mic thread: where a hole starts is told apart here. A stamp gap is upstream (the mic); a queue drop is ours.
            pcmIn++
            val durationUs = pcm.size * 1_000_000L / LiveAudioEncoder.RATE
            mic.block(ptsUs, durationUs, android.os.SystemClock.elapsedRealtime(), firstPictureUs)
            if (lastPcmEndUs != Long.MIN_VALUE) pcmGapMaxUs = maxOf(pcmGapMaxUs, ptsUs - lastPcmEndUs)
            lastPcmEndUs = ptsUs + durationUs
            audioHandler.post {
                if (!silence.mic(ptsUs)) return@post
                if (pendingPcm.offer(pcm to ptsUs)) pcmDropped++
                audioDrain.pcmPosted()
            }
        }
    }

    private fun queueAudioBlock(block: Pair<ShortArray, Long>, index: Int) {
        try {
            val a = checkNotNull(audio)
            val (pcm, pts) = block
            val buf = checkNotNull(a.getInputBuffer(index)); buf.clear()
            val n = minOf(pcm.size, buf.capacity() / 2)
            buf.asShortBuffer().put(pcm, 0, n)
            a.queueInputBuffer(index, 0, n * 2, pts, 0)
        } catch (e: Exception) { fail(e) }
    }

    private fun fail(e: Exception) {
        synchronized(this) { if (failed) return; failed = true }
        videoDone.countDown(); audioDone.countDown()
        onError(e)
    }

    private fun write(isVideo: Boolean, c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) = synchronized(mux) {
        try {
            val eos = info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0
            val buf = c.getOutputBuffer(index)
            // GL mode: the encoder's pts is the slot time on the camera clock (µs of ns); onto the session clock here.
            if (isVideo && inputSurface != null && info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) {
                stalls.output(System.nanoTime())
                val us = stamp(info.presentationTimeUs * 1000)
                if (us == null) { framesDropped++; c.releaseOutputBuffer(index, false); if (eos) videoDone.countDown(); return@synchronized }
                info.presentationTimeUs = us
            }
            if (buf != null && info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) {
                // AAC PTS must not go backwards in the file: a repeated stamp is nudged by 1 µs.
                if (!isVideo) { if (info.presentationTimeUs <= lastAudioUs) info.presentationTimeUs = lastAudioUs + 1; lastAudioUs = info.presentationTimeUs }
                val bytes = ByteArray(info.size); buf.position(info.offset); buf.get(bytes)
                if (isVideo && firstPictureUs == null) firstPictureUs = info.presentationTimeUs
                if (isVideo && audio != null && silence.picture(info.presentationTimeUs)) audioHandler.post { pullSilence() }
                if (isVideo) keyCadence(info.presentationTimeUs, info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0)
                if (isVideo) synchronized(queuedNs) { queuedNs.remove(info.presentationTimeUs) }
                    ?.let { MediaStages.frames.add("iso_encode", System.nanoTime() - it) }
                if (muxing) toFile(isVideo, bytes, info.presentationTimeUs, info.flags)
                else {
                    val accepted = early.offer(isVideo) {
                        Triple(isVideo, bytes, MediaCodec.BufferInfo().apply { set(0, info.size, info.presentationTimeUs, info.flags) })
                    }
                    if (!accepted && isVideo) framesDropped++
                }
            }
            c.releaseOutputBuffer(index, false)
            if (eos) (if (isVideo) videoDone else audioDone).countDown()
        } catch (e: Throwable) { fail(e.asException("iso")) }
    }

    /**
     * The encoder spaces keyframes by frame count at the configured rate; a camera giving 2-4 fps (run 51904479070)
     * would get one every 8-15 s, and the file grows (and a kill loses) only per keyframe. Ask for one when a second
     * of pictures has gone by without.
     */
    private fun keyCadence(ptsUs: Long, key: Boolean) {
        if (key || lastKeyUs == Long.MIN_VALUE) { lastKeyUs = ptsUs; return }
        if (ptsUs - lastKeyUs >= 1_000_000 && (syncAskedUs == Long.MIN_VALUE || ptsUs - syncAskedUs >= 1_000_000)) {
            syncAskedUs = ptsUs
            runCatching { video.setParameters(android.os.Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) }) }
        }
    }

    private fun counted(isVideo: Boolean, size: Int) {
        if (isVideo) {
            videoSamples++
            lastEncodedPictureMs = android.os.SystemClock.elapsedRealtime()
        } else audioSamples++
        bytes += size
    }

    /** Encoder thread: hand one sample to the file thread, never waiting. A stalled disk drops (counted) and fails. */
    private fun toFile(isVideo: Boolean, bytes: ByteArray, ptsUs: Long, flags: Int) {
        if (failed) return
        if (queuedBytes.get() + bytes.size > MAX_QUEUED) {
            fileDrops++
            fail(java.io.IOException("ISO file thread behind"))
            return
        }
        queuedBytes.addAndGet(bytes.size.toLong())
        counted(isVideo, bytes.size)
        val key = flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
        fileHandler.post {
            queuedBytes.addAndGet(-bytes.size.toLong())
            val w = writer ?: return@post
            try {
                val data = if (isVideo) FragmentedIsoWriter.lengthPrefixed(FragmentedIsoWriter.annexB(java.nio.ByteBuffer.wrap(bytes))) { n ->
                    val t = n[0].toInt() and 0x1f; t != 7 && t != 8 && t != 9
                } else bytes
                if (!w.add(if (isVideo) 0 else 1, data, ptsUs, key)) return@post
                if (isVideo) pictureGap = w.pictureGap
                written++
                fragments = w.fragments
            } catch (e: Throwable) {
                // Disk full or an I/O fault: everything fsynced so far stays; the take ends as incomplete. Live goes on.
                w.abandon(); writer = null
                main { fail(e.asException("iso-file")) }
            }
        }
    }

    private fun main(work: () -> Unit) = handler.post(work)

    internal fun formatReady(isVideo: Boolean, format: MediaFormat) = synchronized(mux) {
        try {
            if (isVideo) { videoFormat = format; videoTrack = 0 } else { audioFormat = format; audioTrack = 1 }
            if (videoTrack >= 0 && (audio == null || audioTrack >= 0) && !muxing && !fileSealed) {
                val tracks = trackSpecs(checkNotNull(videoFormat), audioFormat)
                openFile(tracks)
                muxing = true
                // The writer starts at the first video keyframe; it refuses earlier non-key video itself.
                early.drain { (v, bytes, info) -> toFile(v, bytes, info.presentationTimeUs, info.flags) }
            }
        } catch (e: Exception) { fail(e) }
    }

    /**
     * Opens the writer without waiting for it: a codec callback holds [mux] here. Samples posted after this run after
     * it (one FIFO thread), bounded by [MAX_QUEUED]. A failed or overdue open fails the take; a writer that opens late
     * is still closed by [finish].
     */
    private fun openFile(tracks: List<FragmentedIsoWriter.TrackSpec>) {
        val opened = java.util.concurrent.atomic.AtomicBoolean()
        fileHandler.post {
            try {
                hooks.openingFile()
                writer = FragmentedIsoWriter(file, tracks, captureStartUnixMs = captureStartUnixMs)
            } catch (e: Throwable) {
                main { fail(e.asException("iso-file")) }
            } finally { opened.set(true) }
        }
        handler.postDelayed({ if (!opened.get()) fail(java.io.IOException("ISO file open timed out")) }, OPEN_TIMEOUT_MS)
    }

    private fun trackSpecs(v: MediaFormat, a: MediaFormat?): List<FragmentedIsoWriter.TrackSpec> {
        fun csd(f: MediaFormat, k: String): ByteArray = checkNotNull(f.getByteBuffer(k)).let { b -> ByteArray(b.remaining()).also { b.duplicate().get(it) } }
        val sps = FragmentedIsoWriter.annexB(java.nio.ByteBuffer.wrap(csd(v, "csd-0"))).first()
        val pps = FragmentedIsoWriter.annexB(java.nio.ByteBuffer.wrap(csd(v, "csd-1"))).first()
        val list = mutableListOf(FragmentedIsoWriter.TrackSpec(FragmentedIsoWriter.Codec.Avc(FragmentedIsoWriter.avcC(sps, pps)),
            90_000, width, height, rotation))
        if (a != null) list += FragmentedIsoWriter.TrackSpec(FragmentedIsoWriter.Codec.Aac(csd(a, "csd-0"), LiveAudioEncoder.RATE, 1, audioBits),
            LiveAudioEncoder.RATE)
        return list
    }

    private inner class VideoCallback : MediaCodec.Callback() {
        override fun onInputBufferAvailable(c: MediaCodec, index: Int) {
            if (accepting) freeVideo.add(index) else endVideo(index)
        }
        override fun onOutputBufferAvailable(c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) = write(true, c, index, info)
        override fun onError(c: MediaCodec, e: MediaCodec.CodecException) = fail(e)
        override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) = formatReady(true, format)
    }

    private inner class AudioCallback : MediaCodec.Callback() {
        override fun onInputBufferAvailable(c: MediaCodec, index: Int) {
            audioDrain.inputAvailable(index)
            if (audioDrain.complete) audioDrainLatch?.countDown()
        }
        override fun onOutputBufferAvailable(c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) = write(false, c, index, info)
        override fun onError(c: MediaCodec, e: MediaCodec.CodecException) = fail(e)
        override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) = formatReady(false, format)
    }

    private var videoEnded = false
    private var audioEnded = false
    private var audioDrainLatch: CountDownLatch? = null
    private fun endVideo(index: Int) {
        if (videoEnded) return
        videoEnded = true
        runCatching { video.queueInputBuffer(index, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM) }.onFailure { videoDone.countDown() }
    }

    companion object {
        /** File-thread backlog limit: ~10 s at 5 Mb/s, ~1.4 s at 45 Mb/s. Beyond it the disk cannot keep up. */
        const val MAX_QUEUED = 8L * 1024 * 1024
        const val OPEN_TIMEOUT_MS = 2_000L
    }
    private fun endAudio(index: Int) {
        queueAudioEos(index)
    }

    private fun queueAudioEos(index: Int) {
        val a = audio ?: return
        if (audioEnded) return
        audioEnded = true
        runCatching { a.queueInputBuffer(index, 0, 0, maxOf(0, lastAudioUs + 1), MediaCodec.BUFFER_FLAG_END_OF_STREAM) }
            .onFailure { audioDone.countDown() }
    }

    /** Audio-handler confined. */
    private fun pullSilence() {
        audioDrain.pcmPosted()
        if (audioDrain.complete) audioDrainLatch?.countDown()
    }

    /** Audio-handler confined. */
    private fun finishAudioDrain(done: CountDownLatch) {
        audioDrainLatch = done
        silence.finishing()
        audioDrain.finish()
        if (audioDrain.complete) done.countDown()
    }

    /**
     * Ends the take: no more input, end-of-stream into both encoders, wait for them to drain (bounded), close the
     * file. Blocking (bounded): call off the rig and camera threads.
     *
     * [onClosed] runs once, on the file thread, after the writer is closed: publish the file only from there, never
     * because this call returned (a slow disk can outlast the wait; a hung one never calls). It must not block.
     * `clean` means the last fragment was fsynced with at least one video sample and both encoders drained.
     */
    fun finish(timeoutMs: Long = 3_000, onClosed: (clean: Boolean) -> Unit) {
        val stopRequestedMs = android.os.SystemClock.elapsedRealtime()
        val drainLatch = CountDownLatch(1)
        synchronized(pcmAdmission) {
            accepting = false
            if (audio == null) drainLatch.countDown()
            else {
                mic.stop(stopRequestedMs)
                audioHandler.post { finishAudioDrain(drainLatch) }
            }
        }
        if (inputSurface != null) handler.post { if (!videoEnded) { videoEnded = true
            runCatching { video.signalEndOfInputStream() }.onFailure { videoDone.countDown() } } }
        else handler.post { freeVideo.poll()?.let { endVideo(it) } }
        val audioWasDrained = drainLatch.await(timeoutMs, TimeUnit.MILLISECONDS)
        if (!audioWasDrained) {
            // Incomplete audio drain is not a codec fault: preserve the normal codec shutdown path.
            audioHandler.post {
                pcmDropped += audioDrain.timeout()
            }
        }
        val drained = videoDone.await(timeoutMs, TimeUnit.MILLISECONDS) and audioDone.await(timeoutMs, TimeUnit.MILLISECONDS)
        val stopped = CountDownLatch(1)
        val audioStopped = CountDownLatch(1)
        // After the last camera-thread copy has left (no input image is written after the codec's memory goes).
        inputUsers.close { handler.post { runCatching { video.stop() }; runCatching { video.release() }; runCatching { inputSurface?.release() }; stopped.countDown()
            flushPressure() } }
        audioHandler.post { runCatching { audio?.stop() }; runCatching { audio?.release() }; audioStopped.countDown() }
        stopped.await(timeoutMs, TimeUnit.MILLISECONDS)
        audioStopped.await(timeoutMs, TimeUnit.MILLISECONDS)
        thread.quitSafely()
        audioThread.quitSafely()
        synchronized(mux) { fileSealed = true }
        // The file thread runs after every queued sample: the last fragment, fsynced.
        // A slow disk may need longer than the encoders: the queue is at most MAX_QUEUED bytes.
        closeThenReport(fileHandler, timeoutMs + 5_000, {
            val w = writer
            val closed = w != null && runCatching { w.close() }.isSuccess
            val ok = closed && videoSamples > 0
            if (w != null) fragments = w.fragments
            writer = null
            ok && !failed && drained && audioWasDrained
        }) { clean ->
            pictureGap = pictureGap || hasTrailingPictureGap(lastEncodedPictureMs, stopRequestedMs)
            fileThread.quitSafely()
            onClosed(clean)
        }
    }
}

/** Allow jitter at 2 fps. Measure from the stop request, not from the end of codec or disk drain. */
internal fun hasTrailingPictureGap(lastPictureMs: Long?, stopRequestedMs: Long): Boolean =
    lastPictureMs == null || stopRequestedMs - lastPictureMs >= 1_000L
