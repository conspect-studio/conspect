package studio.conspect.cast.tv.iso.camera

/** Camera2 capture-start observations, not encoded PTS or evidence of absolute sync. Sensor
 * times share the elapsed-realtime domain only when realtime is true. Elapsed bounds mark
 * worker requests, not exposure boundaries; queued callbacks can straddle those requests. */
internal data class SensorClock(
    val realtime: Boolean,
    val firstNs: Long,
    val lastNs: Long,
    val frames: Long,
    val gaps: Long,
    val regressions: Long,
    val startElapsedNs: Long,
    val stopElapsedNs: Long,
)

/** One take, camera worker only. No sample list, I/O or per-frame allocations. */
internal class SensorSamples {
    private var active = false
    private var realtime = false
    private var startNs = 0L
    private var first = 0L
    private var last = 0L
    private var frames = 0L
    private var gaps = 0L
    private var regressions = 0L
    var snapshot: SensorClock? = null
        private set

    fun start(realtime: Boolean, elapsedNs: Long) {
        this.realtime = realtime
        startNs = elapsedNs
        active = true
    }

    fun observe(timestamp: Long) {
        if (!active) return
        when {
            frames == 0L -> first = timestamp
            timestamp <= last -> regressions++
            timestamp - last > 50_000_000L -> gaps++
        }
        last = timestamp
        frames++
    }

    fun stop(elapsedNs: Long) {
        if (!active) return
        active = false
        if (frames > 0) snapshot = SensorClock(realtime, first, last, frames, gaps, regressions, startNs, elapsedNs)
    }
}
