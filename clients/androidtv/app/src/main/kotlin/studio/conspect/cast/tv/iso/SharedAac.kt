package studio.conspect.cast.tv.iso

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.MediaMuxer
import android.os.SystemClock
import studio.conspect.cast.tv.iso.camera.LocalMicSource
import java.io.File
import java.nio.ByteOrder

/** Only for contiguous input to our 48 kHz mono AAC-LC encoder. Each access unit decodes
 * to 1024 samples regardless of the size of the AudioRecord read that triggered output.
 * Keep the first PTS; refuse regressions and deviations of a full frame or more. */
internal class AacPacketClock {
    private var origin = -1L
    private var previous = -1L
    private var frames = 0L
    var maxErrorUs = 0L
        private set
    var gapsUs = 0L
        private set

    fun next(raw: Long): Long {
        require(raw > previous)
        if (frames == 0L) origin = raw else gapsUs += maxOf(0, raw - previous - 21_334)
        val delta = frames * 1_024_000_000L / 48_000
        require(origin <= Long.MAX_VALUE - delta)
        val pts = origin + delta
        maxErrorUs = maxOf(maxErrorUs, kotlin.math.abs(pts - raw))
        check(maxErrorUs < 21_333)
        previous = raw
        frames++
        return pts
    }
}

/** Worker-confined ordered mic writer. Only for a new private reservation; never starts a sensor.
 * The owner stops the ISO input before finish and retains responsibility for interrupted files. */
internal class SharedAac private constructor(private val codec: MediaCodec, private val mux: MediaMuxer) : AutoCloseable {
    companion object {
        fun open(reservation: File): SharedAac {
            require(reservation.isFile && reservation.length() == 0L)
            val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_AAC)
            try {
                val format = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_AAC, 48000, 1).apply {
                    setInteger(MediaFormat.KEY_AAC_PROFILE, MediaCodecInfo.CodecProfileLevel.AACObjectLC)
                    setInteger(MediaFormat.KEY_BIT_RATE, 128000)
                }
                codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                codec.start()
                return SharedAac(codec, MediaMuxer(reservation.path, MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4))
            } catch (failure: Throwable) {
                codec.release()
                throw failure
            }
        }
    }

    private val samples = ShortArray(960)
    private val info = MediaCodec.BufferInfo()
    private var track = -1
    private val clock = AacPacketClock()
    val maxErrorUs get() = clock.maxErrorUs
    val gapsUs get() = clock.gapsUs
    private var ended = false
    var count = 0L
        private set
    var packets = 0
        private set

    fun feed(mic: LocalMicSource): Boolean {
        check(!ended && mic.isoAllowed())
        val chunk = mic.pollIso(samples) ?: return false
        try {
            check(chunk.first == count)
            val index = input(SystemClock.elapsedRealtime() + 3000)
            checkNotNull(codec.getInputBuffer(index)).order(ByteOrder.nativeOrder()).asShortBuffer().put(samples, 0, chunk.count)
            check(mic.isoAllowed())
            codec.queueInputBuffer(index, 0, chunk.count * 2, count * 1_000_000 / 48_000, 0)
            count += chunk.count
            return true
        } finally { samples.fill(0) }
    }

    fun finish() {
        check(!ended && count > 0)
        ended = true
        val deadline = SystemClock.elapsedRealtime() + 5000
        codec.queueInputBuffer(input(deadline), 0, 0, count * 1_000_000 / 48_000, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
        drain(deadline, true)
        check(packets * 1024L >= count)
        mux.stop()
    }

    private fun input(deadline: Long): Int {
        while (true) {
            drain(deadline, false)
            val index = codec.dequeueInputBuffer(5000)
            if (index >= 0) return index
        }
    }

    private fun drain(deadline: Long, eos: Boolean) {
        while (true) {
            check(SystemClock.elapsedRealtime() < deadline)
            val index = codec.dequeueOutputBuffer(info, if (eos) 5000 else 0)
            if (index == MediaCodec.INFO_TRY_AGAIN_LATER && !eos) return
            if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                check(track == -1)
                track = mux.addTrack(codec.outputFormat)
                mux.start()
            }
            if (index < 0) continue
            try {
                if (info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) {
                    // Encoder priming before the first input sample is outside this reservation.
                    if (info.presentationTimeUs >= 0) {
                        check(track >= 0)
                        info.presentationTimeUs = clock.next(info.presentationTimeUs)
                        mux.writeSampleData(track, checkNotNull(codec.getOutputBuffer(index)), info)
                        packets++
                    }
                }
                if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) {
                    check(eos)
                    return
                }
            } finally { codec.releaseOutputBuffer(index, false) }
        }
    }

    override fun close() {
        try { mux.release() } finally { codec.release() }
    }
}
