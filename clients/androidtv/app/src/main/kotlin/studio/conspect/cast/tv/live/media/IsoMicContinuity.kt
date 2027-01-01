package studio.conspect.cast.tv.live.media

/** Separate session stamps from delivery time. Called under PCM admission; readers only need [lost]. */
internal class IsoMicContinuity {
    @Volatile var lost = false
        private set
    private var endUs: Long? = null
    private var lastArrivalMs: Long? = null

    fun failed() { lost = true }

    fun block(ptsUs: Long, durationUs: Long, arrivalMs: Long, firstPictureUs: Long?) {
        val previous = endUs ?: firstPictureUs
        if (previous != null && ptsUs - previous > GAP_MS * 1_000) failed()
        if (lastArrivalMs?.let { arrivalMs - it >= GAP_MS } == true) failed()
        endUs = ptsUs + durationUs
        lastArrivalMs = arrivalMs
    }

    fun stop(stopMs: Long) {
        if (lastArrivalMs?.let { stopMs - it >= GAP_MS } != false) failed()
    }

    private companion object { const val GAP_MS = 1_000L }
}
