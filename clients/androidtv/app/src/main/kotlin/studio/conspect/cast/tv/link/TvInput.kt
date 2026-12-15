package studio.conspect.cast.tv.link

enum class TvFocus { REVIEW, REJECT, ACCEPT }
enum class Dpad { UP, DOWN, LEFT, RIGHT }

/**
 * TV approval D-pad table. Unlisted keys have no effect and are consumed (never a platform focus search):
 * Review: Down (to Reject). Reject: Up (Review), Right (Accept). Accept: Left (Reject), Up (Review).
 * Accept is only reachable while enabled.
 */
object TvNav {
    fun move(from: TvFocus, key: Dpad, acceptEnabled: Boolean = true): TvFocus = when (from) {
        TvFocus.REVIEW -> if (key == Dpad.DOWN) TvFocus.REJECT else from
        TvFocus.REJECT -> when (key) {
            Dpad.UP -> TvFocus.REVIEW
            Dpad.RIGHT -> if (acceptEnabled) TvFocus.ACCEPT else from
            else -> from
        }
        TvFocus.ACCEPT -> when (key) { Dpad.LEFT -> TvFocus.REJECT; Dpad.UP -> TvFocus.REVIEW; else -> from }
    }
}

/**
 * A press fires only for a fresh, non-repeat key-down at least [holdMs] after focus arrived, completed by the key-up
 * of the same device and key code. A key already held on arrival (up only), an early or repeated down, a different
 * key or device, and focus loss all cancel it.
 */
class PressGuard(private val holdMs: Long) {
    private var focusedAt: Long? = null
    private var armed = false
    private var device = 0
    private var key = 0

    fun onFocus(nowMs: Long) { focusedAt = nowMs; armed = false }
    fun onFocusLost() { focusedAt = null; armed = false }
    fun cancel() { armed = false }

    fun onKeyDown(nowMs: Long, repeat: Boolean, deviceId: Int, keyCode: Int) {
        val f = focusedAt
        val fresh = f != null && !repeat && !armed && nowMs - f >= holdMs
        // A second key (or a repeat) while a press is open cancels it rather than starting another.
        armed = fresh
        if (fresh) { device = deviceId; key = keyCode }
    }

    /** True exactly when this key-up completes a valid press. */
    fun onKeyUp(deviceId: Int, keyCode: Int): Boolean {
        val fire = armed && deviceId == device && keyCode == key
        armed = false
        return fire
    }

    companion object { const val ACCEPT_HOLD_MS = 1000L }
}
