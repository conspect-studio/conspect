package studio.conspect.cast.tv.live.media

/** Synthetic producer only. Emit relative timing for a bounded number of stalls per encoder. */
internal class InputPressure(private val log: (String) -> Unit) {
    private var remaining = 24
    private var previousNs = 0L
    private var previousPts = 0L
    private var count = 0L
    private var arrivalUs = 0L
    private var stampUs = 0L

    fun arrived(nowNs: Long, ptsUs: Long) {
        if (remaining == 0) return
        if (count != 0L) {
            arrivalUs = (nowNs - previousNs) / 1_000
            stampUs = ptsUs - previousPts
        }
        count++
        previousNs = nowNs
        previousPts = ptsUs
    }

    fun finish(nowNs: Long, queued: Boolean) {
        if (remaining == 0) return
        val admissionUs = (nowNs - previousNs) / 1_000
        if (queued && admissionUs < 50_000 && arrivalUs < 50_000) return
        remaining--
        log("input_pressure n=$count queued=$queued arrival_us=$arrivalUs pts_delta_us=$stampUs admission_us=$admissionUs")
    }
}
