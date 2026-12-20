package studio.conspect.cast.tv.iso

import android.media.MediaExtractor
import android.media.MediaFormat
import java.io.File

/** Estimate missing audio between the earliest and latest video PTS. This is neither a
 * decode nor a lip-sync test. Count only the union of AAC intervals within the video span;
 * leading audio, overlap and padding after the last picture cannot hide missing sound. */
internal class AudioCoverage {
    private var first = Long.MAX_VALUE
    private var last = -1L
    private var previous = -1L
    private var end = -1L
    private var supplied = 0L
    private var packetsInSpan = 0L
    private var valid = true

    fun video(pts: Long) {
        check(pts >= 0 && previous < 0)
        first = minOf(first, pts)
        last = maxOf(last, pts)
    }

    fun audio(pts: Long) {
        if (pts <= previous || pts < 0) valid = false
        previous = pts
        if (!valid || pts >= last) return
        // This recorder uses AAC-LC at 48 kHz: ceil(1024 * 1e6 / 48000) microseconds.
        val next = pts + minOf(21_334L, last - pts)
        if (next > first) packetsInSpan++
        supplied += (next - maxOf(first, end, pts)).coerceAtLeast(0L)
        end = next
    }

    fun covered(): Boolean {
        if (!valid || first >= last || supplied <= 0) return false
        val span = last - first
        // Flag gross omissions, not timing jitter. Short clips must still cover at least half.
        val required = span - minOf(500_000L, span / 2)
        // Keep the rounded union for timestamp jitter, but never credit more samples
        // than the overlapping packets contain. Three AAC packets span exactly 64 ms.
        // Divide first so even a malformed near-Long.MAX_VALUE span cannot overflow.
        val neededPackets = required / 64_000L * 3 + (required % 64_000L * 3 + 63_999L) / 64_000L
        return supplied >= required && packetsInSpan >= neededPackets
    }
}

/** Private finalized descriptor, store worker only. No audio payload or device clock is retained. */
internal fun audioCovered(file: File): Boolean {
    if (!file.inputStream().use { completeIsoContainer(it.channel) }) return false
    val reader = MediaExtractor()
    try {
        file.inputStream().use { reader.setDataSource(it.fd) }
        if (reader.trackCount != 2) return false
        val coverage = AudioCoverage()
        fun scan(mime: String, sample: (Long) -> Unit) {
            val track = (0 until reader.trackCount).single { reader.getTrackFormat(it).getString(MediaFormat.KEY_MIME) == mime }
            if (mime == MediaFormat.MIMETYPE_AUDIO_AAC) {
                check(reader.getTrackFormat(track).getInteger(MediaFormat.KEY_SAMPLE_RATE) == 48_000)
            }
            reader.selectTrack(track)
            reader.seekTo(0, MediaExtractor.SEEK_TO_PREVIOUS_SYNC)
            do {
                check(reader.sampleTrackIndex == track)
                sample(reader.sampleTime)
            } while (reader.advance())
            reader.unselectTrack(track)
        }
        scan(MediaFormat.MIMETYPE_VIDEO_AVC, coverage::video)
        scan(MediaFormat.MIMETYPE_AUDIO_AAC, coverage::audio)
        return coverage.covered()
    } finally {
        reader.release()
    }
}
