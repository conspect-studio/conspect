package studio.conspect.cast.tv.live.media

/**
 * Stands in for a chosen mic that never delivers (#1081). The MP4 opens only once both encoders have a format, and the
 * AAC encoder has none without input, so a dead mic lost the picture too. After [graceUs] of picture with no PCM (or at
 * the end of a shorter take) silence is fed on the picture's clock, never ahead of it. The first real block ends the
 * silence for good. A take that used it has lost sound ([used]). Thread-safe, pure.
 */
internal class IsoSilenceFill(private val graceUs: Long = 2_000_000) {
    private var firstUs: Long? = null
    private var latestUs = 0L
    private var blocks = 0L
    private var micArrived = false
    private var finishing = false

    @get:Synchronized val used: Boolean get() = blocks > 0

    /** A picture sample at [ptsUs]. True when silence may now be pulled. */
    @Synchronized fun picture(ptsUs: Long): Boolean {
        if (firstUs == null) firstUs = ptsUs
        latestUs = maxOf(latestUs, ptsUs)
        return due()
    }

    /** No more input is coming: a take shorter than the grace is filled too. */
    @Synchronized fun finishing() { finishing = true }

    /** A real block at [ptsUs]. False: silence already covers that time, so it must be discarded. */
    @Synchronized fun mic(ptsUs: Long): Boolean {
        micArrived = true
        return blocks == 0L || ptsUs >= at(blocks)
    }

    /** The stamp of the next silent block, or null when none is due. */
    @Synchronized fun next(): Long? = if (due() && at(blocks) <= latestUs) at(blocks).also { blocks++ } else null

    private fun due(): Boolean {
        val first = firstUs ?: return false
        return !micArrived && (finishing || latestUs - first >= graceUs)
    }

    private fun at(block: Long) = checkNotNull(firstUs) + block * LiveAudioEncoder.BLOCK * 1_000_000L / LiveAudioEncoder.RATE
}
