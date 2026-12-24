package studio.conspect.cast.tv.live.service

/**
 * Restart policy for one part of the broadcast (camera, mic, video encoder, audio encoder): a failure restarts that
 * part only, at once the first time, then with backoff, never giving up while live. A part that ran for
 * [healthyMs] counts as healthy again. Pure; the rig schedules the returned delay.
 */
internal class PartRestarter(private val healthyMs: Long = 30_000,
    private val ladderMs: LongArray = longArrayOf(0, 500, 1_000, 2_000, 5_000, 10_000)) {
    private var failures = 0
    private var startedAtMs: Long? = null

    fun started(nowMs: Long) { startedAtMs = nowMs }

    /** Delay before the next start. */
    fun failed(nowMs: Long): Long {
        val s = startedAtMs
        if (s != null && nowMs - s >= healthyMs) failures = 0
        startedAtMs = null
        val d = ladderMs[minOf(failures, ladderMs.lastIndex)]
        failures++
        return d
    }

    val consecutiveFailures: Int get() = failures
}

/** Which parts a call or another app has taken, and whether the user muted. Pure. */
internal data class Takeover(val micTakenByCall: Boolean = false, val cameraTakenByApp: Boolean = false)
