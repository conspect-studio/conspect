package studio.conspect.cast.tv.live.media

import kotlin.math.roundToInt
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTimestamp
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.view.Surface
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit

/** One identity gate per active media epoch; old decoder callbacks cannot report after active-leg promotion. */
internal class MediaFlowEpochGate {
    private var epoch = Long.MIN_VALUE
    private var reported = false
    @Synchronized fun begin(value: Long) { epoch = value; reported = false }
    @Synchronized fun report(value: Long): Boolean {
        if (value != epoch || reported) return false
        reported = true
        return true
    }
}

/** One compressed frame from the network, already in decoder form (Annex-B for H.264, raw AU for AAC). */
internal class Coded(val data: ByteArray, val ptsUs: Long, val key: Boolean)

/** What a codec error looked like, for diagnosis: no media bytes, no URL. */
internal data class CodecFault(
    val kind: String,
    val codecName: String?,
    val errorCode: Int?,
    val diagnostic: String?,
    val recoverable: Boolean?,
    val transient: Boolean?,
    val lastInputSize: Int?,
    val lastInputKey: Boolean?,
    val lastInputPtsUs: Long?,
) {
    override fun toString() = "CodecFault(kind=$kind, codec=$codecName, code=$errorCode, diag=$diagnostic, " +
        "recoverable=$recoverable, transient=$transient, lastIn=$lastInputSize/${if (lastInputKey == true) "key" else "delta"}/$lastInputPtsUs)"

    companion object {
        fun of(e: Exception, codecName: String?, last: Coded?): CodecFault {
            val ce = e as? MediaCodec.CodecException
            return CodecFault(e.javaClass.simpleName, codecName,
                if (ce != null && Build.VERSION.SDK_INT >= 23) ce.errorCode else null,
                ce?.diagnosticInfo, ce?.isRecoverable, ce?.isTransient, last?.data?.size, last?.key, last?.ptsUs)
        }
    }
}

/** What to do after a codec error. Pure so the rule is testable: rebuild at once, a backoff only after repeats. */
internal class DecoderRecovery(private val windowMs: Long = 10_000, private val freeRebuilds: Int = 3,
    private val backoffMs: LongArray = longArrayOf(250, 1_000, 2_000, 5_000)) {
    private val recent = ArrayDeque<Long>()
    /** Delay before rebuilding; never gives up. */
    fun nextDelayMs(nowMs: Long): Long {
        while (recent.isNotEmpty() && nowMs - recent.first() > windowMs) recent.removeFirst()
        recent.addLast(nowMs)
        val extra = recent.size - freeRebuilds
        return if (extra <= 0) 0 else backoffMs[minOf(extra - 1, backoffMs.lastIndex)]
    }
    val inWindow: Int get() = recent.size
}

/**
 * H.264 decoder to a Surface (#1070 slice 1). Low latency: `KEY_LOW_LATENCY` where offered, frames released with
 * their render time from the [PlaybackClock], late frames dropped, never queued without bound. Input is pushed
 * through a bounded queue; a full queue means the decoder fell behind, so the owner flushes and resyncs at the next
 * keyframe instead of growing latency (the same rule as the engine: bounded queues drop, never grow).
 *
 * A codec error never ends playback: the codec is rebuilt at once on the same thread (with a short backoff only
 * after repeated errors), the owner resyncs at the next keyframe, and the details go to [Listener.onFault]. Callbacks
 * from a flushed or replaced codec are recognised by [generation] and ignored.
 *
 * Runs on its own HandlerThread with the async MediaCodec callback. Never blocks the caller.
 */
internal class VideoDecoder(
    private val surface: Surface,
    private val config: AvcConfig,
    private val width: Int,
    private val height: Int,
    private val clock: PlaybackClock,
    private val clockLock: Any,
    private val listener: Listener,
    private val lowLatency: Boolean = true,
    private val nowMs: () -> Long = { android.os.SystemClock.elapsedRealtime() },
    private val onReleased: () -> Unit = {},
) {
    interface Listener {
        fun onConfigured() {}
        fun onFirstDecoded() {}
        fun onFirstFrame()
        fun onRendered(ptsUs: Long)
        /** The system displayed [ptsUs] at [systemNs] by its own clock (never an echo of our request). */
        fun onDisplayed(ptsUs: Long, systemNs: Long) {}
        /** Input fell behind or a frame could not be fed: resync at the next keyframe. */
        fun onBacklog()
        /** A codec error; the decoder is already rebuilding. The owner resyncs at the next keyframe. */
        fun onFault(fault: CodecFault) {}
        /** Could not create a decoder at all (no AVC decoder): retried by the owner, never fatal to publishing. */
        fun onError(e: Exception)
    }

    private val thread = HandlerThread("return-video").apply { start() }
    /** Fault boundary: a throw on the decoder thread is a codec fault (rebuilt), never the process. */
    private val handler: Handler = GuardedHandler(thread.looper, "return-video") { e -> fault(e) }
    private val input = ArrayBlockingQueue<Coded>(INPUT_CAPACITY)
    private val freeInputs = ArrayDeque<Int>()
    private val recovery = DecoderRecovery()
    private var codec: MediaCodec? = null
    /** Bumped on every flush and rebuild; a callback carrying an older value is stale. */
    private var generation = 0
    private var lastInput: Coded? = null
    @Volatile private var released = false
    private var reportFirst = true
    @Volatile var dropped = 0L
        private set
    /** The last frame the system reports as displayed, and when (System.nanoTime); 0 = never reported. */
    @Volatile var displayedPtsUs = 0L
        private set
    @Volatile var displayedAtNs = 0L
        private set
    /** Requested release time per pts, until the system reports that frame (bounded). */
    private val requested = object : LinkedHashMap<Long, Long>() {
        override fun removeEldestEntry(e: MutableMap.MutableEntry<Long, Long>?) = size > 64
    }
    /** Display reports that only echoed our requested time, and ones that did not (an independent clock). */
    @Volatile var echoed = 0L
        private set
    @Volatile var independent = 0L
        private set
    /** When the last rendered frame is due on screen (monotonic ns). */
    @Volatile var lastRenderAtNs = 0L
        private set
    @Volatile var rendered = 0L
        private set
    @Volatile var rebuilds = 0L
        private set
    @Volatile var lastFault: CodecFault? = null
        private set
    @Volatile var codecName: String? = null
        private set

    fun start() = handler.post { build() }

    private fun build() {
        if (released) return
        var configuring: MediaCodec? = null
        try {
            val c = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            configuring = c
            val f = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height)
            f.setByteBuffer("csd-0", java.nio.ByteBuffer.wrap(config.csd0))
            f.setByteBuffer("csd-1", java.nio.ByteBuffer.wrap(config.csd1))
            f.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, maxInputSize(width, height))
            if (lowLatency && Build.VERSION.SDK_INT >= 30) f.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            f.setInteger(MediaFormat.KEY_PRIORITY, 0) // realtime
            val gen = ++generation
            freeInputs.clear()
            c.setCallback(guarded("return-video", { e -> if (gen == generation) fault(e) }, Callback(gen)), handler)
            c.configure(f, surface, null, 0)
            // The system's own render timestamp (API 23+): when the frame really reached the display, independent of
            // our PlaybackClock. Used only for the A/V offset diagnostic. Not every surface reports it.
            if (Build.VERSION.SDK_INT >= 23) runCatching {
                c.setOnFrameRenderedListener({ _, ptsUs, systemNs ->
                    if (released || gen != generation || codec !== c) return@setOnFrameRenderedListener
                    // An echo: the reported time is the release time we asked for (within 0.5 ms), i.e. our own
                    // audio-following schedule, not a display clock. Run c217e77b: every frame on the emulator.
                    val asked = requested.remove(ptsUs)
                    if (asked != null && kotlin.math.abs(systemNs - asked) < 500_000L) { echoed++; return@setOnFrameRenderedListener }
                    displayedPtsUs = ptsUs; displayedAtNs = systemNs; independent++
                    listener.onDisplayed(ptsUs, systemNs)
                }, handler)
            }
            c.start()
            codec = c
            configuring = null
            codecName = runCatching { c.name }.getOrNull()
            listener.onConfigured()
        } catch (e: Exception) {
            // A disappearing preview can fail configure/start before the codec belongs to the decoder.
            if (configuring != null) {
                generation++
                runCatching { configuring?.release() }
            }
            if (codec == null) listener.onError(e) else fault(e)
        }
    }

    /** Called from the network thread. Returns false when the queue is full (backlog). */
    fun push(frame: Coded): Boolean {
        if (released) return false
        if (!input.offer(frame)) { listener.onBacklog(); return false }
        handler.post(::feed)
        return true
    }

    /**
     * Drop everything queued and in the codec; wait for a keyframe again (the caller resyncs the gate). Done as a
     * rebuild, not MediaCodec.flush(): setCallback is illegal on an executing codec (the IllegalStateException seen on
     * the emulator), and a fresh codec with a new [generation] makes every stale callback harmless. Not a fault.
     */
    fun flush() = handler.post {
        input.clear()
        val old = codec
        codec = null
        generation++
        freeInputs.clear()
        runCatching { old?.stop() }
        runCatching { old?.release() }
        if (old != null) build()
        reportFirst = true
    }

    private fun feed() {
        val c = codec ?: return
        while (freeInputs.isNotEmpty()) {
            val frame = input.poll() ?: return
            val index = freeInputs.removeFirst()
            try {
                val buf = c.getInputBuffer(index) ?: { freeInputs.addFirst(index); null }() ?: continue
                buf.clear()
                if (frame.data.size > buf.capacity()) {
                    // Feeding the rest would decode against a missing reference until the next IDR: resync instead.
                    dropped++
                    freeInputs.addFirst(index)
                    input.clear()
                    listener.onBacklog()
                    return
                }
                buf.put(frame.data)
                lastInput = frame
                c.queueInputBuffer(index, 0, frame.data.size, frame.ptsUs, if (frame.key) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
            } catch (e: Exception) { fault(e); return }
        }
    }

    /** Thread: [handler]. Rebuild now (or after a short backoff when errors repeat); the owner resyncs. */
    private fun fault(e: Exception) {
        if (released) return
        val f = CodecFault.of(e, codecName, lastInput)
        lastFault = f
        val old = codec
        codec = null
        generation++
        freeInputs.clear()
        input.clear()
        runCatching { old?.stop() }
        runCatching { old?.release() }
        rebuilds++
        listener.onFault(f)
        val delay = recovery.nextDelayMs(nowMs())
        if (delay == 0L) build() else handler.postDelayed({ build() }, delay)
    }

    private inner class Callback(private val gen: Int) : MediaCodec.Callback() {
        private fun stale() = released || gen != generation

        override fun onInputBufferAvailable(c: MediaCodec, index: Int) {
            if (stale()) return
            freeInputs.addLast(index); feed()
        }

        override fun onOutputBufferAvailable(c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
            if (stale()) { runCatching { c.releaseOutputBuffer(index, false) }; return }
            val now = System.nanoTime()
            val at: Long = synchronized(clockLock) {
                if (!clock.anchored) clock.anchor(info.presentationTimeUs, now)
                clock.renderAtNs(info.presentationTimeUs)
            }
            try {
                if (videoAction(at, now) == FrameAction.DROP) { dropped++; c.releaseOutputBuffer(index, false); return }
                c.releaseOutputBuffer(index, at)
                rendered++
                if (reportFirst) { reportFirst = false; listener.onFirstFrame() }
                lastRenderAtNs = at
                requested[info.presentationTimeUs] = at
                listener.onRendered(info.presentationTimeUs)
            } catch (e: Exception) { fault(e) }
        }

        override fun onError(c: MediaCodec, e: MediaCodec.CodecException) { if (!stale()) fault(e) }
        override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) {}
    }

    @Synchronized fun release() {
        if (released) return
        released = true
        handler.post {
            runCatching { codec?.stop() }
            val freed = runCatching { codec?.release() }.isSuccess
            codec = null
            thread.quitSafely()
            // A failed native release is not proof that it no longer holds the surface.
            if (freed) onReleased()
        }
    }

    companion object {
        const val INPUT_CAPACITY = 12

        /** Worst-case compressed AVC frame: uncompressed 4:2:0 size, at least 1 MiB (an IDR at a high rate). */
        fun maxInputSize(width: Int, height: Int): Int = maxOf(1 shl 20, width * height * 3 / 2)
    }
}

/**
 * AAC-LC decoder to an AudioTrack (#1070 slice 1). The AudioTrack is the master clock: its timestamp (frame
 * position at a monotonic time) is converted back to the media time of the written samples and pushed into the
 * shared [PlaybackClock], which the video decoder follows. Usage is media/communication-aware via [usage] so the
 * return follows the call-style routing chosen for capture (earpiece/headset/speaker) and echo cancellation sees it.
 */
internal class AudioDecoder(
    private val asc: ByteArray,
    private val sampleRate: Int,
    private val channels: Int,
    private val clock: PlaybackClock,
    private val clockLock: Any,
    private val usage: Int,
    private val listener: Listener,
) {
    interface Listener {
        fun onFirstAudio()
        fun onError(e: Exception)
    }

    private val thread = HandlerThread("return-audio").apply { start() }
    /** Fault boundary: a throw on the decoder thread goes to the listener (the return rebuilds), never the process. */
    private val handler: Handler = GuardedHandler(thread.looper, "return-audio") { e -> if (!released) listener.onError(e) }
    private val input = ArrayBlockingQueue<Coded>(INPUT_CAPACITY)
    private var codec: MediaCodec? = null
    private var track: AudioTrack? = null
    @Volatile private var released = false
    @Volatile var volume = 1f
        set(v) { field = v.coerceIn(0f, 1f); handler.post { track?.setVolume(if (muted) 0f else field) } }
    @Volatile var muted = false
        set(v) { field = v; handler.post { track?.setVolume(if (v) 0f else volume) } }
    private var written = 0L // frames written to the track since the last flush
    /** Frames handed to the AudioTrack since start, and the peak |sample| of the last block (0..32767). */
    @Volatile var playedFrames = 0L
        private set
    /** Frames out of the decoder, and frames dropped because more than [MAX_PENDING_MS] was waiting. */
    @Volatile var decodedFrames = 0L
        private set
    @Volatile var droppedFrames = 0L
        private set
    /** Decoded PCM waiting for room in the track: a burst from the network is played late, not thrown away. */
    internal class Pcm(val buf: java.nio.ByteBuffer, val ptsUs: Long) { var started = false }
    private val pendingQueue = PendingPcmQueue()
    private val pending get() = pendingQueue.blocks
    /** Live-edge trims: AAC frames dropped from the input queue and ms of PCM dropped before the track. */
    @Volatile var edgeDroppedUnits = 0L
        private set
    @Volatile var edgeDroppedPcmMs = 0L
        private set
    /**
     * Written-frame index to media time, one entry per contiguous run of PCM. A live-edge trim (or a network gap)
     * starts a new run, so the DAC position still maps to the right media time after frames were skipped.
     */
    private val runs = ArrayDeque<LongArray>()
    private val drainTick = Runnable { drain() }
    @Volatile var lastPeak = 0
        private set
    /** The media time that reached the DAC at [lastPlayedAtNs] (AudioTrack timestamp): what is audible, when. */
    @Volatile var lastPlayedMediaUs = Long.MIN_VALUE
        private set
    @Volatile var lastPlayedAtNs = 0L
        private set
    /** Delay stages (diagnostics): newest pts given to the decoder, newest pts out of it. */
    @Volatile var lastInPtsUs = Long.MIN_VALUE
        private set
    @Volatile var lastOutPtsUs = Long.MIN_VALUE
        private set
    /** PCM decoded but not yet taken by the AudioTrack, ms. */
    val pendingMs: Long get() = pendingQueue.bytes * 1000L / (sampleRate * channels * 2)
    /** PCM in the AudioTrack not yet at the DAC (written minus the timestamp's position, advanced to now), ms. */
    @Volatile var trackMs = -1L
        private set
    private var firstMediaUs = Long.MIN_VALUE
    private var reportFirst = true
    private val ts = AudioTimestamp()
    private val freeInputs = ArrayDeque<Int>()

    fun start() = handler.post {
        if (released) return@post
        try {
            val c = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_AAC)
            // Publish ownership before configuration so release also handles a partial startup.
            codec = c
            val f = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_AAC, sampleRate, channels)
            f.setByteBuffer("csd-0", java.nio.ByteBuffer.wrap(asc))
            f.setInteger(MediaFormat.KEY_IS_ADTS, 0)
            c.setCallback(guarded("return-audio", { e -> if (!released) listener.onError(e) }, callback), handler)
            c.configure(f, null, null, 0)
            c.start()
            val mask = if (channels == 1) AudioFormat.CHANNEL_OUT_MONO else AudioFormat.CHANNEL_OUT_STEREO
            val min = AudioTrack.getMinBufferSize(sampleRate, mask, AudioFormat.ENCODING_PCM_16BIT)
            val builder = AudioTrack.Builder()
                .setAudioAttributes(AudioAttributes.Builder().setUsage(usage)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build())
                .setAudioFormat(AudioFormat.Builder().setSampleRate(sampleRate).setChannelMask(mask)
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT).build())
                // Run 76152a50: the track itself held 224-270 ms of the ~300 ms return delay at the old 200 ms size.
                // Talkback wants the live edge: ~80 ms (or the device minimum), the network burst cushion is upstream.
                // Capacity for stalls; the level in use starts at TRACK_MS and follows the edge target (setTrackLevel).
                .setBufferSizeInBytes(maxOf(min, sampleRate * channels * 2 * TRACK_CAP_MS / 1000))
                .setTransferMode(AudioTrack.MODE_STREAM)
            if (Build.VERSION.SDK_INT >= 26) builder.setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            val output = builder.build()
            track = output
            output.setVolume(if (muted) 0f else volume)
            output.play()
            setTrackLevel()
        } catch (e: Exception) {
            if (!released) {
                release()
                listener.onError(e)
            }
        }
    }

    fun push(frame: Coded): Boolean {
        if (released) return false
        // Full: drop the OLDEST queued frame, never the newest (dropping the newest keeps a standing delay forever).
        var refused = false
        while (!input.offer(frame)) { if (input.poll() != null) { edgeDroppedUnits++; refused = true } }
        val postedAt = SystemClock.uptimeMillis()
        handler.post {
            // How late this thread ran: large values mean the process was descheduled (an emulator stall), which
            // tells a stall-caused underrun from a policy that oscillates.
            val late = SystemClock.uptimeMillis() - postedAt
            lateMs = maxOf(lateMs * 7 / 8, late)
            stalls.add(late)
            trimToLiveEdge(frame.ptsUs); feed()
        }
        return !refused
    }

    /**
     * The AudioTrack's buffer level follows the edge target ([LiveEdge.trackLevelMs]). Run f386d714: all 11 steady
     * underruns came while the audio thread ran 90-180 ms late, i.e. the 80 ms track ran dry with PCM waiting
     * upstream. Only the track's own level absorbs a stall of the writing thread. API 24+ (minSdk).
     */
    @Volatile var trackLevelMs = TRACK_MS.toLong()
        private set
    private fun setTrackLevel() {
        val t = track ?: return
        val ms = LiveEdge.trackLevelMs(edge.targetMs)
        runCatching { t.setBufferSizeInFrames((sampleRate * ms / 1000).toInt()) }
            .onSuccess { trackLevelMs = it.toLong() * 1000 / sampleRate }
    }

    /** Decaying max of handler lateness, ms. Thread: handler. */
    private var lateMs = 0L
    private val edge = EdgeController()
    private val underrunGate = UnderrunGate(START_GRACE_MS).also { it.restart(0, SystemClock.elapsedRealtime()) }
    private var rateApplied = 1.0
    /** Ahead figures refused as implausible (timestamp jumps: a looped source, a new leg). */
    @Volatile var implausibleAhead = 0L
        private set
    /** Trim / underrun events with time, ahead, target and lateness ("t=12.3s trim ahead=412 target=150 late=3"). */
    fun edgeEvents(): List<String> = edge.events()
    val edgeTargetMs: Long get() = edge.targetMs
    /** Share of the last [EdgeController.EVENTS] decisions spent at a corrected rate, as "fast/slow" counts. */
    fun rateCounts(): String = edge.rateCounts()

    /**
     * Thread: handler. Return audio is talkback: it plays at the live edge, never behind it. When the newest received
     * audio is more than [EDGE_BOUND_MS] ahead of what is audible, drop whole coded frames (oldest first), then
     * decoded PCM not yet in the track, until [EDGE_TARGET_MS] remains. One clean skip instead of a standing delay.
     * Audio only: video follows the audio clock, so a late picture can never hold the sound back.
     */
    private fun trimToLiveEdge(newestUs: Long) {
        val played = lastPlayedMediaUs.takeIf { it != Long.MIN_VALUE } ?: return
        val ahead = LiveEdge.ahead(newestUs, played, System.nanoTime() - lastPlayedAtNs, rateApplied)
        if (ahead == null) { implausibleAhead++; return }
        val now = SystemClock.elapsedRealtime()
        val u = underruns
        if (underrunGate.counts(u, now)) { edge.underrun(now, ahead, lateMs); setTrackLevel() }
        val before = edge.targetMs
        val d = edge.decide(now, ahead, lateMs)
        if (edge.targetMs != before) setTrackLevel()
        if (d.rate != rateApplied) {
            rateApplied = d.rate
            runCatching { track?.playbackRate = (sampleRate * d.rate).roundToInt() }
        }
        if (!d.cut) return
        val inputs = input.toList()
        val plan = LiveEdge.plan(ahead, pending.map { Pair(it.buf.remaining() * 1000L / (sampleRate * channels * 2), it.started) },
            inputs.map { it.ptsUs }, newestUs, bound = 0, target = edge.targetMs)
        if (plan.isEmpty) return
        // Pending: whole unstarted buffers in order, the started head (if any) kept.
        val droppedPcmBytes = pendingQueue.cut(plan.pendingFrom, plan.pendingCount)
        edgeDroppedPcmMs += droppedPcmBytes * 1000L / (sampleRate * channels * 2)
        repeat(plan.inputCount) { if (input.size > 1 && input.poll() != null) edgeDroppedUnits++ }
        // Whole coded frames and whole decoded buffers only; the PCM after the splice fades in over a few ms, so
        // the jump between the last sample played and the next one cannot click.
        fadeInNext = true
        synchronized(trimTimes) { trimTimes.addLast(SystemClock.elapsedRealtime()) }
        trimEvents++
    }

    /**
     * The one end-to-end live-edge figure (ms): the newest audio received minus the media time audible now (DAC
     * timestamp advanced to now). The trim bound, the 60 s steady window and audio_buffered_ms all use it.
     */
    fun aheadMs(newestUs: Long): Long? {
        val played = lastPlayedMediaUs.takeIf { it != Long.MIN_VALUE } ?: return null
        return LiveEdge.ahead(newestUs, played, System.nanoTime() - lastPlayedAtNs, rateApplied)
    }

    /** Set by a trim: the next PCM written to the track fades in ([SpliceFade]). Thread: handler. */
    private var fadeInNext = false
    private val trimTimes = ArrayDeque<Long>()
    /** Live-edge trims since start (each trim is one event, however many units it dropped). */
    @Volatile var trimEvents = 0L
        private set
    /** What a listener hears missing: wall time the DAC did not advance ([SilenceMeter]). */
    internal val silence = SilenceMeter()
    /** How late the audio thread ran ([StallCounter]): the emulator's scheduling, stated beside the result. */
    internal val stalls = StallCounter()

    /** AudioTrack underruns since start (API 24+): a too-small track buffer shows here, not in the delay. */
    val underruns: Int get() = runCatching { track?.underrunCount ?: 0 }.getOrDefault(0)
    /**
     * Live-edge trims in the last minute. A steady rate (rather than a few after network bursts) means the sender and
     * receiver clocks drift apart; that needs a rate fix, not trimming.
     */
    fun trimsLastMinute(): Int = synchronized(trimTimes) {
        val cut = SystemClock.elapsedRealtime() - 60_000
        while (trimTimes.isNotEmpty() && trimTimes.first() < cut) trimTimes.removeFirst()
        trimTimes.size
    }

    fun flush() = handler.post {
        input.clear(); freeInputs.clear()
        runCatching { codec?.flush(); codec?.start() }
        runCatching { track?.pause(); track?.flush(); track?.play() }
        pendingQueue.clear()
        written = 0; firstMediaUs = Long.MIN_VALUE; runs.clear()
        reportFirst = true
        // A new leg: what was audible belongs to the old timeline.
        lastPlayedMediaUs = Long.MIN_VALUE
        underrunGate.restart(underruns, SystemClock.elapsedRealtime())
    }

    private fun feed() {
        val c = codec ?: return
        while (freeInputs.isNotEmpty()) {
            val frame = input.poll() ?: return
            val index = freeInputs.removeFirst()
            try {
                val buf = c.getInputBuffer(index) ?: continue
                buf.clear()
                if (frame.data.size > buf.capacity()) { freeInputs.addFirst(index); continue }
                buf.put(frame.data)
                c.queueInputBuffer(index, 0, frame.data.size, frame.ptsUs, 0)
                lastInPtsUs = frame.ptsUs
            } catch (e: Exception) { listener.onError(e); return }
        }
    }

    private val callback = object : MediaCodec.Callback() {
        override fun onInputBufferAvailable(c: MediaCodec, index: Int) { freeInputs.addLast(index); feed() }
        override fun onOutputBufferAvailable(c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
            val t = track
            try {
                val out = c.getOutputBuffer(index)
                if (t != null && out != null && info.size > 0) {
                    if (firstMediaUs == Long.MIN_VALUE) firstMediaUs = info.presentationTimeUs - written * 1_000_000L / sampleRate
                    out.position(info.offset); out.limit(info.offset + info.size)
                    lastPeak = peakOf(out.duplicate().order(java.nio.ByteOrder.nativeOrder()).asShortBuffer())
                    decodedFrames += info.size / (2 * channels)
                    lastOutPtsUs = info.presentationTimeUs
                    // Copy out (the codec buffer goes back now), queue, and write without blocking the codec thread.
                    val copy = java.nio.ByteBuffer.allocateDirect(info.size).order(java.nio.ByteOrder.nativeOrder())
                    copy.put(out); copy.flip()
                    pendingQueue.add(Pcm(copy, info.presentationTimeUs))
                    // The started head cannot be discarded, but it must not exempt the rest of the queue from its cap.
                    val limit = sampleRate * channels * 2 * MAX_PENDING_MS / 1000
                    droppedFrames += pendingQueue.trim(limit) / (2 * channels)
                    drain()
                }
                c.releaseOutputBuffer(index, false)
            } catch (e: Exception) { listener.onError(e) }
        }
        override fun onError(c: MediaCodec, e: MediaCodec.CodecException) { listener.onError(e) }
        override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) {}
    }

    /** Thread: handler. Write as much pending PCM as the track takes now; retry shortly while any is left. */
    private fun drain() {
        val t = track ?: return
        handler.removeCallbacks(drainTick)
        while (pending.isNotEmpty()) {
            val p = pending.first()
            val b = p.buf
            if (!p.started && fadeInNext) {
                fadeInNext = false
                SpliceFade.fadeIn(b, channels, sampleRate)
            }
            if (!p.started) {
                // A new run when this PCM does not continue the last one (a live-edge trim or a network gap; 20 ms slack).
                p.started = true
                val last = runs.lastOrNull()
                val expected = last?.let { it[1] + (written - it[0]) * 1_000_000L / sampleRate }
                if (expected == null || kotlin.math.abs(p.ptsUs - expected) > 20_000L) {
                    runs.addLast(longArrayOf(written, p.ptsUs))
                    while (runs.size > 64) runs.removeFirst()
                }
            }
            val want = b.remaining()
            val n = t.write(b, want, AudioTrack.WRITE_NON_BLOCKING)
            if (n < 0) { pendingQueue.clear(); return }
            if (n > 0) {
                pendingQueue.consumed(n)
                written += n / (2 * channels); playedFrames += n / (2 * channels)
                if (reportFirst) { reportFirst = false; listener.onFirstAudio() }
            }
            if (b.hasRemaining()) break
            pending.removeFirst()
        }
        syncClock(t)
        if (pending.isNotEmpty()) handler.postDelayed(drainTick, 5)
    }

    private fun syncClock(t: AudioTrack) {
        if (firstMediaUs == Long.MIN_VALUE || !t.getTimestamp(ts)) return
        val run = runs.lastOrNull { it[0] <= ts.framePosition } ?: runs.firstOrNull() ?: return
        // Frames are media samples whatever the playback rate: the map needs no rate term (see LiveEdge.ahead).
        val mediaUs = LiveEdge.mediaAt(run[0], run[1], ts.framePosition, sampleRate)
        lastPlayedMediaUs = mediaUs; lastPlayedAtNs = ts.nanoTime
        silence.at(ts.framePosition, ts.nanoTime, sampleRate * rateApplied)
        val atDacNow = ts.framePosition + (System.nanoTime() - ts.nanoTime) * sampleRate / 1_000_000_000L
        trackMs = (written - atDacNow) * 1000L / sampleRate
        synchronized(clockLock) { clock.followAudio(mediaUs, ts.nanoTime) }
    }

    fun release() {
        if (released) return
        released = true
        handler.post {
            runCatching { track?.stop() }; runCatching { track?.release() }
            runCatching { codec?.stop() }; runCatching { codec?.release() }
            track = null; codec = null
            thread.quitSafely()
        }
    }

    companion object {
        const val INPUT_CAPACITY = 24; const val MAX_PENDING_MS = 300
        /** Live edge for return audio: trim when more than BOUND is queued ahead of the ear, down to TARGET. */
        const val EDGE_BOUND_MS = LiveEdge.BOUND_MS; const val EDGE_TARGET_MS = LiveEdge.TARGET_MS
        const val TRACK_MS = 200
        const val START_GRACE_MS = 2_000L
        const val TRACK_CAP_MS = 500
    }
}

/** PCM waiting for the track. A partly written head is protected; old unstarted blocks are still evicted behind it. */
internal class PendingPcmQueue {
    internal val blocks = ArrayDeque<AudioDecoder.Pcm>()
    // Only the decoder handler mutates the queue. Other threads read this count for playback stats.
    @Volatile var bytes: Int = 0
        private set

    fun add(block: AudioDecoder.Pcm) {
        blocks.addLast(block)
        bytes += block.buf.remaining()
    }

    /** Drop oldest unstarted blocks until total queued bytes fit, returning the exact dropped byte count. */
    fun trim(limitBytes: Int): Int {
        var dropped = 0
        val iterator = blocks.iterator()
        while (bytes > limitBytes && iterator.hasNext()) {
            val block = iterator.next()
            if (block.started) continue
            val size = block.buf.remaining()
            iterator.remove()
            bytes -= size
            dropped += size
        }
        return dropped
    }

    /** Remove [count] unstarted blocks beginning at [from], leaving a started head untouched. */
    fun cut(from: Int, count: Int): Int {
        if (count <= 0) return 0
        var dropped = 0
        val kept = ArrayDeque<AudioDecoder.Pcm>(blocks.size)
        var index = 0
        var remaining = count
        while (blocks.isNotEmpty()) {
            val block = blocks.removeFirst()
            if (index >= from && remaining > 0 && !block.started) {
                val size = block.buf.remaining()
                bytes -= size
                dropped += size
                remaining--
            } else {
                kept.addLast(block)
            }
            index++
        }
        blocks.addAll(kept)
        return dropped
    }

    fun consumed(count: Int) { bytes -= count }
    fun clear() { blocks.clear(); bytes = 0 }
}

/**
 * Live-edge policy for return audio (talkback), pure. When the end-to-end figure ([AudioDecoder.aheadMs]) exceeds
 * [BOUND_MS], drop the oldest whole units until it is at most [TARGET_MS]: decoded buffers not yet started (a started
 * head stays; the old loop stopped at it, which is why run c217e77b held 145-161 ms of pending PCM and trimmed 1-3
 * times while 380 ms ahead), then coded frames, always keeping the newest coded frame.
 */
internal object LiveEdge {
    const val BOUND_MS = 250L
    const val TARGET_MS = 150L
    /** AAC-LC frame at 48 kHz, for coded frames whose span is not known from a neighbour. */
    const val CODED_MS = 21L

    data class Plan(val pendingFrom: Int, val pendingCount: Int, val inputCount: Int, val droppedMs: Long) {
        val isEmpty get() = pendingCount == 0 && inputCount == 0
    }

    /** [pending]: (ms, started) oldest first. [inputPtsUs]: coded frames waiting, oldest first. */
    /** Plausible range of the ahead figure. Outside it the two timestamps are on different timelines. */
    const val AHEAD_MIN_MS = -500L
    const val AHEAD_MAX_MS = 10_000L

    /**
     * Newest received minus audible now, ms, or null when implausible. A looped source or a new leg restarts
     * timestamps, and run cc16dc21's steady window read -28895 ms. The policy must never act on such a value.
     */
    fun ahead(newestUs: Long, playedMediaUs: Long, sincePlayedNs: Long, rate: Double = 1.0): Long? {
        if (sincePlayedNs < 0 || sincePlayedNs > 2_000_000_000L) return null // stale DAC timestamp
        // Since the timestamp the DAC consumed media at [rate] × wall time.
        val ms = (newestUs - (playedMediaUs + (sincePlayedNs / 1_000 * rate).toLong())) / 1_000
        return ms.takeIf { it in AHEAD_MIN_MS..AHEAD_MAX_MS }
    }

    /**
     * The track's buffer level for an edge target: the target less ~100 ms kept upstream, 200..400 ms. The floor
     * (lead, after run 51856589238: worst audio-thread stall 173 ms against an 80-120 ms track, 3 raw underruns) is
     * the 200 ms fill: a stall of the writing thread up to ~200 ms plays out of the track instead of a gap. Delay and
     * gaps are reported together (play steady: delay_ms with underruns and silent_ms).
     */
    fun trackLevelMs(targetMs: Long): Long = (targetMs - 100).coerceIn(TRACK_FLOOR_MS, 400)
    const val TRACK_FLOOR_MS = 200L

    /** Media time of DAC frame [frame] in the run that started at written frame [runFrame] with media [runUs]. */
    fun mediaAt(runFrame: Long, runUs: Long, frame: Long, sampleRate: Int): Long = runUs + (frame - runFrame) * 1_000_000L / sampleRate

    fun plan(aheadMs: Long, pending: List<Pair<Long, Boolean>>, inputPtsUs: List<Long>, newestUs: Long,
             bound: Long = BOUND_MS, target: Long = TARGET_MS): Plan {
        if (aheadMs <= bound || aheadMs <= target) return Plan(0, 0, 0, 0)
        var excess = aheadMs - target
        val from = if (pending.firstOrNull()?.second == true) 1 else 0
        var pc = 0
        for (k in from until pending.size) {
            if (pending[k].second) break
            val ms = pending[k].first
            if (ms > excess) break
            excess -= ms; pc++
        }
        var ic = 0
        if (pc == pending.size - from) {
            for (k in 0 until inputPtsUs.size - 1) {
                val ms = ((inputPtsUs[k + 1] - inputPtsUs[k]) / 1_000).takeIf { it in 1..200 } ?: CODED_MS
                if (ms > excess) break
                excess -= ms; ic++
            }
        }
        return Plan(from, pc, ic, aheadMs - target - excess)
    }
}

/**
 * The return-audio edge, pure (lead, run cc16dc21: 6 trims and 4 underruns a minute at a 177 ms median, i.e. the buffer
 * swinging through both edges). Glitch-free beats the last 50 ms:
 * - Adaptive target: starts at [START_MS]; every underrun raises it by [UNDERRUN_STEP_MS] (to [MAX_MS]), and after
 *   [CALM_MS] with no underrun it falls by [SHRINK_STEP_MS] (to [MIN_MS]). It grows fast and shrinks slowly.
 * - Small errors are corrected by rate, not by cutting: beyond ±[DEADBAND_MS] of the target the track plays
 *   [RATE_STEP] (0.5 %) fast or slow, below the threshold where a voice audibly changes pitch.
 * - A cut only for a large error (> target + [CUT_EXCESS_MS], e.g. a network burst), at most once per [CUT_GAP_MS].
 * - An underrun while the thread ran late (> [LATE_MS]) is logged as a stall. It still raises the target, since the
 *   ear heard it.
 */
internal class EdgeController {
    companion object {
        // The 200 ms track fill (trackLevelMs floor) plus ~100 ms kept upstream: 300 ms to start and at least.
        const val START_MS = 300L; const val MIN_MS = 300L; const val MAX_MS = 500L
        const val UNDERRUN_STEP_MS = 40L; const val SHRINK_STEP_MS = 10L; const val CALM_MS = 30_000L
        const val DEADBAND_MS = 30L; const val RATE_STEP = 0.005
        const val CUT_EXCESS_MS = 200L; const val CUT_GAP_MS = 5_000L; const val LATE_MS = 50L
        const val EVENTS = 64
    }

    data class Decision(val rate: Double, val cut: Boolean)

    var targetMs = START_MS
        private set
    private var calmSince = -1L
    private var lastCut = Long.MIN_VALUE / 2
    private var startMs = -1L
    private val log = ArrayDeque<String>()
    private var fast = 0L; private var slow = 0L; private var even = 0L

    private fun record(now: Long, kind: String, ahead: Long, late: Long) {
        if (startMs < 0) startMs = now
        val line = "t=${(now - startMs) / 100 / 10.0}s $kind ahead=$ahead target=$targetMs late=$late" +
            if (late > LATE_MS) " stalled" else ""
        synchronized(log) { log.addLast(line); while (log.size > EVENTS) log.removeFirst() }
        runCatching { android.util.Log.i("ReturnEdge", line) }
    }

    fun events(): List<String> = synchronized(log) { log.toList() }
    fun rateCounts(): String = "fast=$fast,slow=$slow,even=$even"

    fun underrun(now: Long, ahead: Long, late: Long) {
        targetMs = minOf(MAX_MS, targetMs + UNDERRUN_STEP_MS)
        calmSince = now
        record(now, "underrun", ahead, late)
    }

    fun decide(now: Long, ahead: Long, late: Long): Decision {
        if (startMs < 0) startMs = now
        if (calmSince < 0) calmSince = now
        if (now - calmSince >= CALM_MS && targetMs > MIN_MS) {
            targetMs = maxOf(MIN_MS, targetMs - SHRINK_STEP_MS); calmSince = now
        }
        if (ahead > targetMs + CUT_EXCESS_MS && now - lastCut >= CUT_GAP_MS) {
            lastCut = now
            record(now, "trim", ahead, late)
            return Decision(1.0, cut = true)
        }
        val rate = when {
            ahead > targetMs + DEADBAND_MS -> 1 + RATE_STEP
            ahead < targetMs - DEADBAND_MS -> 1 - RATE_STEP
            else -> 1.0
        }
        when { rate > 1 -> fast++; rate < 1 -> slow++; else -> even++ }
        return Decision(rate, cut = false)
    }
}

internal fun peakOf(pcm: java.nio.ShortBuffer): Int {
    var peak = 0
    while (pcm.hasRemaining()) { val v = kotlin.math.abs(pcm.get().toInt()); if (v > peak) peak = v }
    return minOf(peak, 32767)
}

/** Blocking helper for tests on device: wait up to [ms] for [cond]. */
internal fun awaitTrue(ms: Long, cond: () -> Boolean): Boolean {
    val end = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(ms)
    while (System.nanoTime() < end) { if (cond()) return true; Thread.sleep(20) }
    return cond()
}

/** A short linear fade-in over the start of 16-bit PCM after a live-edge splice (no click at the join). */
internal object SpliceFade {
    const val FADE_MS = 5

    fun fadeIn(pcm: java.nio.ByteBuffer, channels: Int, sampleRate: Int) {
        val shorts = pcm.duplicate().order(java.nio.ByteOrder.nativeOrder()).asShortBuffer()
        val frames = minOf(shorts.remaining() / channels, sampleRate * FADE_MS / 1000)
        for (f in 0 until frames) for (c in 0 until channels) {
            val i = f * channels + c
            shorts.put(i, (shorts.get(i) * f / frames).toShort())
        }
    }
}

/**
 * Which track underruns count against the edge. Starting the track or a new leg starves it by design. Those, and
 * any within [graceMs] after, never raise the target.
 */
internal class UnderrunGate(private val graceMs: Long, private val burstMs: Long = 1_000) {
    private var seen = 0
    private var graceUntil = Long.MIN_VALUE
    private var lastCounted = Long.MIN_VALUE / 2
    fun restart(count: Int, nowMs: Long) { seen = count; graceUntil = nowMs + graceMs }
    /**
     * True when new underruns appeared outside the grace window. One stall shows as a burst of underruns (run
     * f386d714: three at t=14.8 s); within [burstMs] of a counted one they are the same event and raise nothing.
     */
    fun counts(count: Int, nowMs: Long): Boolean {
        if (count <= seen) return false
        seen = count
        if (nowMs < graceUntil || nowMs - lastCounted < burstMs) return false
        lastCounted = nowMs
        return true
    }
}

/**
 * Silence a listener hears, from the DAC timestamps: between two readings, wall time minus the frames the DAC played
 * (at the applied rate) is time the output stood still. Raw: every gap counts, however close to the last one (the
 * underrun gate only decides the target). Gaps below [floorMs] are timestamp jitter, not audible gaps.
 */
internal class SilenceMeter(private val floorMs: Long = 5) {
    private var lastFrame = -1L
    private var lastNs = 0L
    @Volatile var silentMs = 0L
        private set
    @Volatile var gaps = 0
        private set
    private val recent = ArrayDeque<Pair<Long, Long>>()
    /** The last ≤64 gaps as (monotonic ms at the gap's end, System.nanoTime / 1e6; length ms). */
    @Synchronized fun recentGaps(): List<Pair<Long, Long>> = recent.toList()
    @Synchronized fun at(framePosition: Long, nanoTime: Long, framesPerSecond: Double) {
        if (lastFrame >= 0 && nanoTime > lastNs && framePosition >= lastFrame) {
            val wallMs = (nanoTime - lastNs) / 1_000_000.0
            val playedMs = (framePosition - lastFrame) * 1000.0 / framesPerSecond
            val gap = (wallMs - playedMs).toLong()
            if (gap >= floorMs) {
                silentMs += gap; gaps++
                // When (the DAC timestamp at the gap's end, CLOCK_MONOTONIC ms, as System.nanoTime) and how long: lets a
                // report tell a renewal splice's gap from a stall's. Bounded.
                recent.addLast(nanoTime / 1_000_000 to gap)
                while (recent.size > 64) recent.removeFirst()
            }
        }
        lastFrame = framePosition; lastNs = nanoTime
    }
}

/**
 * Lead: report a renewal's splice gap apart from stall gaps. A gap ending within [windowMs] after a leg switch is the
 * splice's; every other gap in [fromMs, toMs] is a stall's. Returns (splice ms, splice gaps, stall ms, stall gaps).
 */
internal fun splitGaps(gaps: List<Pair<Long, Long>>, switches: List<Long>, fromMs: Long, toMs: Long, windowMs: Long = 1_000): List<Long> {
    var spliceMs = 0L; var splices = 0L; var stallMs = 0L; var stalls = 0L
    for ((end, len) in gaps) {
        if (end < fromMs || end > toMs) continue
        if (switches.any { end >= it && end - it <= windowMs }) { spliceMs += len; splices++ } else { stallMs += len; stalls++ }
    }
    return listOf(spliceMs, splices, stallMs, stalls)
}

/** Audio-thread lateness: count over 50 ms, over 100 ms, and the worst, ms. */
internal class StallCounter {
    @Volatile var over50 = 0
        private set
    @Volatile var over100 = 0
        private set
    @Volatile var worstMs = 0L
        private set
    fun add(lateMs: Long) {
        if (lateMs > 50) over50++
        if (lateMs > 100) over100++
        if (lateMs > worstMs) worstMs = lateMs
    }
    override fun toString() = "over50=$over50;over100=$over100;worst_ms=$worstMs"
}
