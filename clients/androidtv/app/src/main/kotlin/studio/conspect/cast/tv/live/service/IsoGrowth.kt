package studio.conspect.cast.tv.live.service

/**
 * "Recording" means bytes reach the disk (lead, run 51873903508: every tick said iso=true while the take ended
 * unusable). Fed once a second with the take's size on disk; [STALL_MS] without growth is a stall, reported once,
 * and growth again clears it. Pure, tested.
 */
internal class IsoGrowth(private val startMs: Long) {
    companion object { const val STALL_MS = 3_000L }

    private var lastBytes = 0L
    private var grewAtMs = startMs
    var stalled = false
        private set

    /** Returns true exactly when a stall starts. */
    fun sample(nowMs: Long, bytesOnDisk: Long): Boolean {
        if (bytesOnDisk > lastBytes) { lastBytes = bytesOnDisk; grewAtMs = nowMs; stalled = false; return false }
        if (!stalled && nowMs - grewAtMs >= STALL_MS) { stalled = true; return true }
        return false
    }
}
