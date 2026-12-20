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
    private var budgetUs = 0L
    private var remainingThirds = 0L
    private var valid = true
    private var pictures = 0L
    private var packets = 0L

    fun matchesMux(writtenPictures: Long, writtenPackets: Long) =
        pictures == writtenPictures && packets == writtenPackets && covered()

    fun video(pts: Long) {
        check(pts >= 0 && previous < 0)
        pictures++
        first = minOf(first, pts)
        last = maxOf(last, pts)
    }

    fun audio(pts: Long) {
        packets++
        val prior = previous
        if (pts <= previous || pts < 0) valid = false
        previous = pts
        if (!valid || pts >= last) return
        // This recorder uses AAC-LC at 48 kHz: ceil(1024 * 1e6 / 48000) microseconds.
        val next = pts + minOf(21_334L, last - pts)
        if (next <= first) return
        // One 1024-sample packet lasts exactly 64,000 thirds of a microsecond.
        // Clip both edges before adding it to the sample budget. Scale only bounded
        // packet offsets, never absolute timestamps or the whole picture span.
        val inside = minOf(64_000L, (next - pts) * 3) - (first - pts).coerceAtLeast(0L) * 3
        // Equal-duration packets can extend the previous interval by at most their
        // start delta. Preserve the normal 21,333/21,334 us timestamp alternation,
        // but never let a larger overlap replenish the sample budget elsewhere.
        val delta = if (prior < 0) 21_334L else pts - prior
        val added = if (delta < 21_333L) {
            // A second packet clipped at the last picture may add nothing at all.
            val extension = minOf(64_000L, (next - pts) * 3) - (64_000L - delta * 3)
            minOf(inside, extension.coerceAtLeast(0L))
        } else inside
        val thirds = added + remainingThirds
        budgetUs += minOf(thirds / 3, last - first - budgetUs)
        remainingThirds = thirds % 3
        supplied += (next - maxOf(first, end, pts)).coerceAtLeast(0L)
        end = next
    }

    fun covered(): Boolean {
        if (!valid || first >= last || supplied <= 0) return false
        val span = last - first
        // Flag gross omissions, not timing jitter. Short clips must still cover at least half.
        val required = span - minOf(500_000L, span / 2)
        // The rounded union accounts for overlap; the separate budget caps rounding drift.
        return supplied >= required && budgetUs >= required
    }
}

/** Private finalized descriptor, store worker only. No audio payload or device clock is retained. */
internal fun audioCovered(file: File) = inspectCoverage(file) { it.covered() }

internal fun inspectCoverage(file: File, accept: (AudioCoverage) -> Boolean): Boolean {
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
        return accept(coverage)
    } finally {
        reader.release()
    }
}
