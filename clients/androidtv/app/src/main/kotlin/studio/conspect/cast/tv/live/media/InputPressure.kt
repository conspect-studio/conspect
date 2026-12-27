package studio.conspect.cast.tv.live.media

/** Synthetic producer only. Emit relative timing for a bounded number of stalls per encoder. */
internal class InputPressure(private val log: (String) -> Unit) {
    private var remaining = 24
    private var previousNs = 0L
    private var previousPts = 0L
    private var count = 0L
    @Synchronized fun arrived(nowNs: Long, ptsUs: Long): Sample? {
        if (remaining == 0) return null
        val arrivalUs = if (count == 0L) 0L else (nowNs - previousNs) / 1_000
        val stampUs = if (count == 0L) 0L else ptsUs - previousPts
        previousNs = nowNs
        previousPts = ptsUs
        return Sample(++count, nowNs, arrivalUs, stampUs)
    }

    inner class Sample(private val n: Long, private val start: Long, private val arrivalUs: Long, private val stampUs: Long) {
        fun finish(nowNs: Long, queued: Boolean) {
            val admissionUs = (nowNs - start) / 1_000
            if (queued && admissionUs < 50_000 && arrivalUs < 50_000) return
            synchronized(this@InputPressure) {
                if (remaining == 0) return
                remaining--
            }
            runCatching { log("input_pressure n=$n queued=$queued arrival_us=$arrivalUs pts_delta_us=$stampUs admission_us=$admissionUs") }
        }
    }
}
