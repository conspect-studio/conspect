package studio.conspect.cast.tv.live.service

/** Why the ISO is not recording what it should. [problem] is the line on the live screen. */
internal enum class IsoStall(val problem: String) {
    /** Samples were handed over and do not reach the file. Says so even while the camera is out too. */
    STORAGE("The ISO is not writing to storage"),
    /** No picture comes, and nothing is waiting to be written. Sound may still be saved. */
    CAMERA("The ISO is getting no camera picture");

    companion object {
        fun of(problem: String?): IsoStall? = entries.find { it.problem == problem }
    }
}

/**
 * "Recording" means bytes reach the disk (lead, run 51873903508: every tick said iso=true while the take ended
 * unusable). Fed once a second with the take's size on disk; [STALL_MS] without growth is a stall, reported once,
 * and growth again clears it. Pure, tested.
 */
internal class IsoGrowth(private val startMs: Long, recovering: IsoStall? = null) {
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
    private var lastOffered = 0L
    private var grewAtMs = startMs
    private var wroteAtMs = startMs
    private var offeredAtMs = startMs
    private var lastPictures = 0L
    private var pictureAtMs = startMs
    var pictureLost = false
        private set
    private var awaitingFragment = recovering != null
    /** The reason now, or null while the take records. */
    @Volatile var stall: IsoStall? = recovering
        private set
    val stalled: Boolean get() = stall != null
    /** Reasons already reported since the take last recorded: each alerts once, however they alternate. */
    private val reported = setOfNotNull(recovering).toMutableSet()

    /** Old callers: the file size is the only progress signal. */
    fun sample(nowMs: Long, bytesOnDisk: Long): Boolean = sample(nowMs, bytesOnDisk, bytesOnDisk)

    /**
     * [written]: samples the file thread has taken into the file (run 51904479070: at 2-4 fps the first fragment had
     * not been cut 4 s in, the file was still its 1162-byte header, and a healthy take was called stalled). A stall is
     * [STALL_MS] with neither the file nor the writer moving, or [FLUSH_MS] with the file not growing at all.
     * [offered]: bytes the encoders handed over for the file, read after [written]; it tells a disk that does not take
     * them from a camera that gives none. Returns true exactly when a reason is to be reported.
     */
    fun sample(nowMs: Long, bytesOnDisk: Long, written: Long, fragments: Int = 0, pictures: Long? = null,
        offered: Long? = null): Boolean {
        // AAC-only fragments still reach disk during camera loss. Count accepted video separately.
        if (pictures != null && pictures > lastPictures) {
            lastPictures = pictures
            pictureAtMs = nowMs
            offeredAtMs = nowMs
        }
        if (offered != null && offered > lastOffered) { lastOffered = offered; offeredAtMs = nowMs }
        val cameraStalled = pictures != null && nowMs - pictureAtMs >= if (lastPictures == 0L) START_MS else STALL_MS
        if (cameraStalled) pictureLost = true
        val grew = bytesOnDisk > lastBytes
        if (bytesOnDisk > lastBytes) { lastBytes = bytesOnDisk; grewAtMs = nowMs }
        if (written > lastWritten) { lastWritten = written; wroteAtMs = nowMs }
        val moved = maxOf(grewAtMs, wroteAtMs)
        val limit = if (lastBytes == 0L && lastWritten == 0L) START_MS else STALL_MS
        val flat = nowMs - moved >= limit
        val unflushed = lastBytes > 0 && nowMs - grewAtMs >= FLUSH_MS
        val now = cameraStalled || flat || unflushed
        // A replacement file's header or buffered samples alone do not prove recovery.
        val durable = awaitingFragment && fragments > 0
        if (durable) awaitingFragment = false
        if (!now) {
            if (durable || (!awaitingFragment && grew && written > 0)) { stall = null; reported.clear() }
            return false
        }
        val waiting = offeredAtMs > wroteAtMs // handed over later than anything was written
        val storage = pictures == null ||
            (flat && (waiting || (offered == null && !cameraStalled))) ||
            (unflushed && (!cameraStalled || wroteAtMs - grewAtMs >= FLUSH_MS)) ||
            (awaitingFragment && stall == IsoStall.STORAGE)
        val reason = if (storage) IsoStall.STORAGE else IsoStall.CAMERA
        stall = reason
        return reported.add(reason)
    }
}
