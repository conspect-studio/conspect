package studio.conspect.cast.tv.live.service

/**
 * One camera switch at a time, and its way back (lead, #1070). Pure; the rig drives it on its thread.
 * - [tap] starts a switch to the next camera, or does nothing while one is under way (five fast taps end on one
 *   definite camera, with no queue of restarts).
 * - The new camera's first frame within [timeoutMs] makes it the camera in use ([frame]).
 * - The new camera failing to open ([failed]) or giving no frame in time ([tick]) returns to the previous camera;
 *   the live picture comes back from it, and [notice] says what happened.
 */
internal class CameraSwitch(private val timeoutMs: Long = TIMEOUT_MS) {
    /** A switch under way: from [from] to [to], begun at [atMs]. */
    data class Pending(val from: Cam, val to: Cam, val atMs: Long)
    /** How a switch ended: [inUse] is the camera really in use now, [ms] from the tap to its end. */
    data class Done(val from: Cam, val to: Cam, val ok: Boolean, val ms: Long) {
        val inUse: Cam get() = if (ok) to else from
    }

    var pending: Pending? = null
        private set
    /** The last switch that fell back, for the screen; cleared by the next tap. */
    var notice: String? = null
        private set
    val busy: Boolean get() = pending != null

    /** The camera to open now, or null (busy, nothing to switch to, current unknown). */
    fun tap(cams: List<Cam>, currentId: String?, nowMs: Long): Cam? {
        if (pending != null || !CameraChoice.switchable(cams)) return null
        val from = cams.firstOrNull { it.id == currentId } ?: return null
        val to = cams.firstOrNull { it.id == CameraChoice.next(cams, currentId) }?.takeIf { it.id != from.id } ?: return null
        pending = Pending(from, to, nowMs)
        notice = null
        return to
    }

    /** A frame arrived from the camera now open: the switch, if any, succeeded. */
    fun frame(nowMs: Long): Done? = end(ok = true, nowMs)

    /** The new camera failed: back to the previous one (returned as [Done.inUse]). */
    fun failed(nowMs: Long): Done? = end(ok = false, nowMs)

    /** No frame from the new camera within [timeoutMs]: back to the previous one. */
    fun tick(nowMs: Long): Done? = pending?.takeIf { nowMs - it.atMs >= timeoutMs }?.let { end(ok = false, nowMs) }

    private fun end(ok: Boolean, nowMs: Long): Done? {
        val p = pending ?: return null
        pending = null
        if (!ok) notice = couldNotStart(p.to, p.from)
        return Done(p.from, p.to, ok, nowMs - p.atMs)
    }

    companion object {
        const val TIMEOUT_MS = 2_000L
        private fun side(c: Cam) = if (c.front) "front" else "back"
        /** "The front camera could not start · still using the back camera" (sides alike: "this camera"). */
        fun couldNotStart(to: Cam, from: Cam): String =
            if (to.front == from.front) "That camera could not start · still using this camera"
            else "The ${side(to)} camera could not start · still using the ${side(from)} camera"
    }
}
