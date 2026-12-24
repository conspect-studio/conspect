package studio.conspect.cast.tv.live.media

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTimestamp
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.view.Surface
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit

/** One compressed frame from the network, already in decoder form (Annex-B for H.264, raw AU for AAC). */
internal class Coded(val data: ByteArray, val ptsUs: Long, val key: Boolean)

/**
 * H.264 decoder to a Surface (#1070 slice 1). Low latency: `KEY_LOW_LATENCY` where offered, frames released with
 * their render time from the [PlaybackClock], late frames dropped, never queued without bound. Input is pushed
 * through a bounded queue; a full queue means the decoder fell behind, so the owner flushes and resyncs at the next
 * keyframe instead of growing latency (the same rule as the engine: bounded queues drop, never grow).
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
) {
    interface Listener {
        fun onConfigured() {}
        fun onFirstDecoded() {}
        fun onFirstFrame()
        fun onRendered(ptsUs: Long)
        fun onBacklog()
        fun onError(e: Exception)
    }

    private val thread = HandlerThread("return-video").apply { start() }
    private val handler = Handler(thread.looper)
    private val input = ArrayBlockingQueue<Coded>(INPUT_CAPACITY)
    private val freeInputs = ArrayDeque<Int>()
    private var codec: MediaCodec? = null
    @Volatile private var released = false
    private var first = true
    var dropped = 0L
        private set
    var rendered = 0L
        private set

    fun start() = handler.post {
        try {
            val c = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            val f = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height)
            f.setByteBuffer("csd-0", java.nio.ByteBuffer.wrap(config.csd0))
            f.setByteBuffer("csd-1", java.nio.ByteBuffer.wrap(config.csd1))
            if (Build.VERSION.SDK_INT >= 30) f.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            f.setInteger(MediaFormat.KEY_PRIORITY, 0) // realtime
            c.setCallback(callback, handler)
            c.configure(f, surface, null, 0)
            c.start()
            codec = c
            listener.onConfigured()
        } catch (e: Exception) {
            listener.onError(e)
        }
    }

    /** Called from the network thread. Returns false when the queue is full (backlog). */
    fun push(frame: Coded): Boolean {
        if (released) return false
        if (!input.offer(frame)) { listener.onBacklog(); return false }
        handler.post(::feed)
        return true
    }

    /** Drop everything queued and in the codec; wait for a keyframe again (the caller resyncs the gate). */
    fun flush() = handler.post {
        input.clear()
        freeInputs.clear()
        runCatching { codec?.flush(); codec?.start() } // async mode: start() re-arms input callbacks after flush
        first = true
    }

    private fun feed() {
        val c = codec ?: return
        while (freeInputs.isNotEmpty()) {
            val frame = input.poll() ?: return
            val index = freeInputs.removeFirst()
            try {
                val buf = c.getInputBuffer(index) ?: continue
                buf.clear()
                if (frame.data.size > buf.capacity()) { dropped++; freeInputs.addFirst(index); continue }
                buf.put(frame.data)
                c.queueInputBuffer(index, 0, frame.data.size, frame.ptsUs, if (frame.key) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
            } catch (e: Exception) { listener.onError(e); return }
        }
    }

    private val callback = object : MediaCodec.Callback() {
        override fun onInputBufferAvailable(c: MediaCodec, index: Int) { freeInputs.addLast(index); feed() }

        override fun onOutputBufferAvailable(c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
            if (released) return
            if (first) listener.onFirstDecoded()
            val now = System.nanoTime()
            val at: Long = synchronized(clockLock) {
                if (!clock.anchored) clock.anchor(info.presentationTimeUs, now)
                clock.renderAtNs(info.presentationTimeUs)
            }
            try {
                if (videoAction(at, now) == FrameAction.DROP) { dropped++; c.releaseOutputBuffer(index, false); return }
                c.releaseOutputBuffer(index, at)
                rendered++
                if (first) { first = false; listener.onFirstFrame() }
                listener.onRendered(info.presentationTimeUs)
            } catch (e: Exception) { listener.onError(e) }
        }

        override fun onError(c: MediaCodec, e: MediaCodec.CodecException) { listener.onError(e) }
        override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) {}
    }

    fun release() {
        if (released) return
        released = true
        handler.post {
            runCatching { codec?.stop() }
            runCatching { codec?.release() }
            codec = null
            thread.quitSafely()
        }
    }

    companion object { const val INPUT_CAPACITY = 12 }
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
    private val handler = Handler(thread.looper)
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
    @Volatile var lastPeak = 0
        private set
    private var firstMediaUs = Long.MIN_VALUE
    private var first = true
    private val ts = AudioTimestamp()
    private val freeInputs = ArrayDeque<Int>()

    fun start() = handler.post {
        try {
            val c = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_AAC)
            val f = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_AAC, sampleRate, channels)
            f.setByteBuffer("csd-0", java.nio.ByteBuffer.wrap(asc))
            f.setInteger(MediaFormat.KEY_IS_ADTS, 0)
            c.setCallback(callback, handler)
            c.configure(f, null, null, 0)
            c.start()
            codec = c
            val mask = if (channels == 1) AudioFormat.CHANNEL_OUT_MONO else AudioFormat.CHANNEL_OUT_STEREO
            val min = AudioTrack.getMinBufferSize(sampleRate, mask, AudioFormat.ENCODING_PCM_16BIT)
            val builder = AudioTrack.Builder()
                .setAudioAttributes(AudioAttributes.Builder().setUsage(usage)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build())
                .setAudioFormat(AudioFormat.Builder().setSampleRate(sampleRate).setChannelMask(mask)
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT).build())
                .setBufferSizeInBytes(maxOf(min, sampleRate * channels * 2 / 10)) // ~100 ms
                .setTransferMode(AudioTrack.MODE_STREAM)
            if (Build.VERSION.SDK_INT >= 26) builder.setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            track = builder.build().also { it.setVolume(if (muted) 0f else volume); it.play() }
        } catch (e: Exception) { listener.onError(e) }
    }

    fun push(frame: Coded): Boolean {
        if (released) return false
        if (!input.offer(frame)) return false // audio backlog: drop the frame, the clock re-anchors
        handler.post(::feed)
        return true
    }

    fun flush() = handler.post {
        input.clear(); freeInputs.clear()
        runCatching { codec?.flush(); codec?.start() }
        runCatching { track?.pause(); track?.flush(); track?.play() }
        written = 0; firstMediaUs = Long.MIN_VALUE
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
                    // Non-blocking write: a full track drops samples instead of stalling the decoder thread.
                    val n = t.write(out, info.size, AudioTrack.WRITE_NON_BLOCKING)
                    if (n > 0) { written += n / (2 * channels); playedFrames += n / (2 * channels) }
                    if (first && n > 0) { first = false; listener.onFirstAudio() }
                    syncClock(t)
                }
                c.releaseOutputBuffer(index, false)
            } catch (e: Exception) { listener.onError(e) }
        }
        override fun onError(c: MediaCodec, e: MediaCodec.CodecException) { listener.onError(e) }
        override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) {}
    }

    private fun syncClock(t: AudioTrack) {
        if (firstMediaUs == Long.MIN_VALUE || !t.getTimestamp(ts)) return
        val mediaUs = firstMediaUs + ts.framePosition * 1_000_000L / sampleRate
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

    companion object { const val INPUT_CAPACITY = 24 }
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
