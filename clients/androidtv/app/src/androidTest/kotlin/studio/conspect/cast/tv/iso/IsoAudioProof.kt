package studio.conspect.cast.tv.iso

import android.media.AudioFormat
import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.os.SystemClock
import studio.conspect.cast.tv.iso.camera.IsoResult
import studio.conspect.cast.tv.iso.store.IsoTiming
import java.io.File

internal fun IsoResult.workerSpan(): String {
    val time = checkNotNull(clock)
    return ",${(time.stopElapsedNs - time.startElapsedNs) / 1000}"
}

/** Explicit virtual-mic AVD only. Count PCM frames without reading, playing or retaining their contents. */
internal fun decodeVirtualMic(file: File): String {
    val video = IsoTiming.scan(file)
    val reader = MediaExtractor()
    try {
        file.inputStream().use { reader.setDataSource(it.fd) }
        val track = (0 until reader.trackCount).single {
            reader.getTrackFormat(it).getString(MediaFormat.KEY_MIME) == MediaFormat.MIMETYPE_AUDIO_AAC
        }
        reader.selectTrack(track)
        val format = reader.getTrackFormat(track)
        val channels = format.getInteger(MediaFormat.KEY_CHANNEL_COUNT)
        check(channels in 1..2 && format.getInteger(MediaFormat.KEY_SAMPLE_RATE) == 48_000)
        val codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_AAC)
        try {
            codec.configure(format, null, null, 0)
            codec.start()
            // Compare MP4 presentation timestamps only, never device or sensor origins.
            return drainAudio(reader, track, codec, channels) + ",${video.firstUs},${video.lastUs}"
        } finally {
            codec.release()
        }
    } finally {
        reader.release()
    }
}

private fun drainAudio(reader: MediaExtractor, track: Int, codec: MediaCodec, channels: Int): String {
    val info = MediaCodec.BufferInfo()
    val deadline = SystemClock.elapsedRealtime() + 20_000
    var inputEnded = false
    var packets = 0
    var frames = 0L
    var firstInput = -1L
    var lastInput = -1L
    var firstOutput = -1L
    var lastOutput = -1L
    var gaps = 0
    var pcm = false
    while (SystemClock.elapsedRealtime() < deadline) {
        if (!inputEnded) {
            val slot = codec.dequeueInputBuffer(5_000)
            if (slot >= 0) {
                if (reader.sampleTrackIndex == -1) {
                    codec.queueInputBuffer(slot, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                    inputEnded = true
                } else {
                    val pts = reader.sampleTime
                    check(reader.sampleTrackIndex == track && pts > lastInput)
                    if (packets == 0) firstInput = pts else if (pts - lastInput > 32_000) gaps++
                    val size = reader.readSampleData(checkNotNull(codec.getInputBuffer(slot)), 0)
                    check(size > 0)
                    codec.queueInputBuffer(slot, 0, size, pts, 0)
                    packets++
                    lastInput = pts
                    reader.advance()
                }
            }
        }
        val index = codec.dequeueOutputBuffer(info, 5_000)
        if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
            val out = codec.outputFormat
            check(out.getString(MediaFormat.KEY_MIME) == MediaFormat.MIMETYPE_AUDIO_RAW)
            check(out.getInteger(MediaFormat.KEY_SAMPLE_RATE) == 48_000)
            check(out.getInteger(MediaFormat.KEY_CHANNEL_COUNT) == channels)
            check(out.getInteger(MediaFormat.KEY_PCM_ENCODING, AudioFormat.ENCODING_PCM_16BIT) == AudioFormat.ENCODING_PCM_16BIT)
            pcm = true
        }
        if (index < 0) continue
        try {
            if (info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) {
                check(pcm && info.size % (2 * channels) == 0 && info.presentationTimeUs > lastOutput)
                if (frames == 0L) firstOutput = info.presentationTimeUs
                lastOutput = info.presentationTimeUs
                frames += info.size / (2 * channels)
            }
            if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) {
                check(inputEnded && frames >= 48_000 && packets > 1)
                return "48000,$channels,$packets,$frames,${lastInput - firstInput},${lastOutput - firstOutput},$gaps,eos,$firstInput"
            }
        } finally {
            codec.releaseOutputBuffer(index, false)
        }
    }
    error("virtual microphone decoder timeout")
}
