package studio.conspect.cast.tv.link

enum class TvFocus { REVIEW, REJECT, ACCEPT }
enum class Dpad { UP, DOWN, LEFT, RIGHT }

/**
 * TV approval D-pad table (spec r4 + rework). Unlisted keys have no effect:
 * Review: Down only (to Reject). Reject: Up (Review), Right (Accept). Accept: Left (Reject).
 */
object TvNav {
    fun move(from: TvFocus, key: Dpad): TvFocus = when (from) {
        TvFocus.REVIEW -> if (key == Dpad.DOWN) TvFocus.REJECT else from
        TvFocus.REJECT -> when (key) { Dpad.UP -> TvFocus.REVIEW; Dpad.RIGHT -> TvFocus.ACCEPT; else -> from }
        TvFocus.ACCEPT -> if (key == Dpad.LEFT) TvFocus.REJECT else from
    }
}

/**
 * Accept on TV fires only for a fresh, non-repeat key-down at least [HOLD_MS] after focus arrived, followed by its
 * key-up. A key already held when focus arrives, a key-down that came too early, and focus loss all cancel.
 */
class AcceptGuard {
    private var focusedAt: Long? = null
    private var armed = false

    fun onFocus(nowMs: Long) { focusedAt = nowMs; armed = false }
    fun onFocusLost() { focusedAt = null; armed = false }

    fun onKeyDown(nowMs: Long, repeat: Boolean) {
        val f = focusedAt
        armed = f != null && !repeat && nowMs - f >= HOLD_MS
    }

    /** True exactly when this key-up completes a valid press. */
    fun onKeyUp(): Boolean { val fire = armed; armed = false; return fire }

    companion object { const val HOLD_MS = 1000L }
}
