package studio.conspect.cast.tv.live.service

/**
 * "Recording" means bytes reach the disk (lead, run 51873903508: every tick said iso=true while the take ended
 * unusable). Fed once a second with the take's size on disk; [STALL_MS] without growth is a stall, reported once,
 * and growth again clears it. Pure, tested.
 */
internal class IsoGrowth(private val startMs: Long, recovering: Boolean = false) {
    companion object {
        const val STALL_MS = 3_000L
        /** Before the first byte: the camera and encoders are still starting (the header comes with the first format). */
        const val START_MS = 10_000L
        /**
         * The file itself must grow at least this often while samples are being written. A fragment reaches the disk
         * at a video keyframe (~1 s), so a healthy take at any camera rate grows well inside this.
         */
        const val FLUSH_MS = 10_000L
    }

    private var lastBytes = 0L
    private var lastWritten = 0L
    private var grewAtMs = startMs
    private var wroteAtMs = startMs
    private var lastPictures = 0L
    private var pictureAtMs = startMs
    var pictureLost = false
        private set
    private var awaitingFragment = recovering
    @Volatile var stalled = recovering
        private set

    /** Old callers: the file size is the only progress signal. */
    fun sample(nowMs: Long, bytesOnDisk: Long): Boolean = sample(nowMs, bytesOnDisk, bytesOnDisk)

    /**
     * [written]: samples the file thread has taken into the file (run 51904479070: at 2-4 fps the first fragment had
     * not been cut 4 s in, the file was still its 1162-byte header, and a healthy take was called stalled). A stall is
     * [STALL_MS] with neither the file nor the writer moving, or [FLUSH_MS] with the file not growing at all.
     * Returns true exactly when a stall starts.
     */
    fun sample(nowMs: Long, bytesOnDisk: Long, written: Long, fragments: Int = 0, pictures: Long? = null): Boolean {
        // AAC-only fragments still reach disk during camera loss. Count accepted video separately.
        if (pictures != null && pictures > lastPictures) {
            lastPictures = pictures
            pictureAtMs = nowMs
        }
        val cameraStalled = pictures != null && nowMs - pictureAtMs >= if (lastPictures == 0L) START_MS else STALL_MS
        if (cameraStalled) pictureLost = true
        val grew = bytesOnDisk > lastBytes
        if (bytesOnDisk > lastBytes) { lastBytes = bytesOnDisk; grewAtMs = nowMs }
        if (written > lastWritten) { lastWritten = written; wroteAtMs = nowMs }
        val moved = maxOf(grewAtMs, wroteAtMs)
        val limit = if (lastBytes == 0L && lastWritten == 0L) START_MS else STALL_MS
        val now = cameraStalled || nowMs - moved >= limit || (lastBytes > 0 && nowMs - grewAtMs >= FLUSH_MS)
        // A replacement file's header or buffered samples alone do not prove recovery.
        if (!now) {
            if (awaitingFragment) {
                if (fragments > 0) { awaitingFragment = false; stalled = false }
            } else if (grew && written > 0) stalled = false
            return false
        }
        if (!stalled) { stalled = true; return true }
        return false
    }
}
