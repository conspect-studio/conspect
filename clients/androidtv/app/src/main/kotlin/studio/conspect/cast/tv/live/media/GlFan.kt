package studio.conspect.cast.tv.live.media

/**
 * The GL fan-out as the rig sees it ([GlFanOut] on a device; a fake in tests). LiveRig takes a [GlFanFactory] only
 * when the GL path is asked for (glPath); without one the YUV path runs, as before.
 */
internal interface GlFan<S : Any> {
    /** The camera's target: the ingest SurfaceTexture. */
    val cameraSurface: S?
    /** Ingest thread, per camera frame, with its sensor time. */
    var onFrame: ((Long) -> Unit)?
    fun cameraSize(w: Int, h: Int)
    /** A pool added while frames flow, allocated off the ingest thread; [done] false when it could not be had. */
    fun addPool(pool: SlotPool, done: (Boolean) -> Unit)
    fun removePool(name: String)
    /** [fps] null: unpaced, each frame drawn once at its sensor time (the ISO's real timestamps). */
    fun addStream(name: String, pool: String, depth: Int, surface: S, w: Int, h: Int, fps: Int?,
                  onReleased: () -> Unit): Boolean
    /** True when [name] was running: its onReleased runs once its thread has ended. Blocks for that thread. */
    fun removeStream(name: String): Boolean
    fun counts(name: String): FrameQueues.Counts?
    fun maxDrawMs(name: String): Long?
    fun paceCounts(name: String): Triple<Long, Long, Long>?
    fun ingestSkips(pool: String): Long?
    fun release()
}

internal fun interface GlFanFactory<S : Any> {
    /** Null when the shared EGL setup fails (the rig keeps the YUV path and says so). */
    fun start(cameraW: Int, cameraH: Int, pools: List<SlotPool>, onError: (String) -> Unit): GlFan<S>?
}
