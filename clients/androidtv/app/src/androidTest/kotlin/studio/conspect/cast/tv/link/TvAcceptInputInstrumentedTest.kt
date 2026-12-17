package studio.conspect.cast.tv.link

import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.InputDevice
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.ViewTreeObserver
import android.view.Window
import android.widget.Button
import android.widget.ScrollView
import android.widget.TextView
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.json.JSONArray
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.assertNotEquals
import org.junit.Test
import org.junit.runner.RunWith
import studio.conspect.cast.tv.R

/**
 * #850: the TV guarded Accept against real Android key delivery, on the debug-only [FixtureShellActivity] (no grant,
 * network, media or sensor). Run only by scripts/ci_capture_shell.py with `-e class`, so smoke's expected count is unchanged.
 *
 * Keys are injected down and up separately through UiAutomation. What the app actually received is recorded by wrapping
 * the window callback, and the time Accept gained focus is bracketed: the global focus listener runs before the app's own
 * focus listener, and a message posted from it runs after. The guard reads the clock while it handles a key, so the
 * dwell it saw lies between `before - posted` and `after - global`.
 *
 * A case is "pass" only when the required events are recorded as delivered; otherwise it is "inconclusive". A wrong
 * outcome is "fail". Every ignored case ends with a valid press in the same activity, which must be accepted.
 */
@RunWith(AndroidJUnit4::class)
class TvAcceptInputInstrumentedTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val main = Handler(Looper.getMainLooper())
    private var activity: FixtureShellActivity? = null

    // Written and read on the main thread only.
    private val delivered = mutableListOf<Delivered>()
    private var acceptFocusedFrom = -1L
    private var acceptFocusedBy = -1L
    private var sequence = 0

    private data class Delivered(
        val key: String, val action: String, val repeat: Int, val canceled: Boolean, val focus: String,
        val before: Long, val after: Long, val focusFrom: Long, val focusBy: Long,
        val seq: Int, val downTime: Long, val device: Int,
    ) {
        /** The least dwell the app can have seen; 0 when focus completion was not yet recorded. */
        val lower: Long get() = if (focusBy < 0) 0L else maxOf(0L, before - focusBy)
        val upper: Long get() = after - focusFrom
    }

    @After fun finish() {
        val a = activity ?: return
        onMain { a.finish() }
        instrumentation.waitForIdleSync()
        activity = null
    }

    // ------------------------------------------------------------ cases

    @Test fun earlyPress() {
        var record = JSONObject()
        for (attempt in 1..3) {
            launch()
            goToReject()
            clearDelivered()
            tap(KeyEvent.KEYCODE_DPAD_RIGHT)
            instrumentation.waitForIdleSync()
            tap(KeyEvent.KEYCODE_DPAD_CENTER)
            val outcome = settledOutcome()
            val down = find(CENTER, DOWN)
            record = base("early", outcome).put("attempt", attempt)
            val upper = down?.upper
            if (down == null || down.focus != accept() || down.focusBy < 0 || upper == null || upper >= HOLD_MS) {
                record.inconclusive("the press was not delivered to Accept within the guard's dwell")
                finish()
                continue
            }
            record.dwell("down", down)
            if (outcome != APPROVAL) record.failed("a press under 1 s changed the screen") else record.passed()
            if (outcome == APPROVAL) record.control()
            break
        }
        report(record)
    }

    @Test fun validPress() {
        launch()
        goToAccept()
        Thread.sleep(DWELL_MS)
        clearDelivered()
        tap(KeyEvent.KEYCODE_DPAD_CENTER)
        val outcome = settledOutcome()
        val down = find(CENTER, DOWN)
        val record = base("valid", outcome)
        if (down == null || down.focus != accept() || down.lower < HOLD_MS) {
            record.inconclusive("the press was not delivered to Accept after the dwell")
        } else {
            record.dwell("down", down)
            if (outcome == LINKED) record.passed() else record.failed("a valid press was not accepted")
        }
        report(record)
    }

    @Test fun heldBeforeFocus() {
        launch()
        goToReject()
        clearDelivered()
        val downTime = inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_DOWN)
        tap(KeyEvent.KEYCODE_DPAD_RIGHT)
        Thread.sleep(DWELL_MS)
        inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_UP, downTime = downTime)
        val outcome = settledOutcome()
        val down = find(CENTER, DOWN)
        val up = find(CENTER, UP)
        val record = base("held_before_focus", outcome)
        if (down == null || down.focus != reject() || up == null || up.focus != accept() || up.lower < HOLD_MS || repeated()
        ) {
            record.inconclusive("the held key was not delivered as down on Reject and up on Accept after the dwell")
        } else {
            record.dwell("up", up)
            record.ignoredOrFailed(outcome, APPROVAL)
        }
        report(record)
    }

    @Test fun focusLoss() = interrupted("focus_loss", APPROVAL, listOf(KeyEvent.KEYCODE_DPAD_LEFT, KeyEvent.KEYCODE_DPAD_RIGHT)) {
        val left = find("KEYCODE_DPAD_LEFT", DOWN)
        val right = find("KEYCODE_DPAD_RIGHT", DOWN)
        left != null && left.focus == accept() && right != null && right.focus == reject() && find(CENTER, UP)?.focus == accept()
    }

    /**
     * Android TV treats OK and Back pressed within 150 ms as a system key chord (PhoneWindowManager's DPAD_CENTER + BACK
     * rule): Back is then never delivered and OK arrives cancelled. So OK is held well past that window first.
     */
    @Test fun backDuringPress() = interrupted("back", PENDING, listOf(KeyEvent.KEYCODE_BACK), CHORD_CLEAR_MS) {
        find("KEYCODE_BACK", DOWN)?.focus == accept() && find("KEYCODE_BACK", UP) != null && find(CENTER, UP) != null
    }

    @Test fun secondActivationKey() = interrupted("second_key", APPROVAL, listOf(KeyEvent.KEYCODE_ENTER)) {
        find("KEYCODE_ENTER", DOWN)?.focus == accept() && find("KEYCODE_ENTER", UP)?.focus == accept() &&
            find(CENTER, UP)?.focus == accept()
    }

    @Test fun repeatedDown() {
        launch()
        goToAccept()
        Thread.sleep(DWELL_MS)
        clearDelivered()
        val downTime = inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_DOWN)
        inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_DOWN, repeat = 1, downTime = downTime)
        inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_UP, downTime = downTime)
        val outcome = settledOutcome()
        val again = onMain { delivered.firstOrNull { it.key == CENTER && it.action == DOWN && it.repeat > 0 } }
        finishInterruption("repeat", outcome, APPROVAL, again != null && again.focus == accept(), "no repeat was delivered")
    }

    @Test fun cancelledUp() {
        launch()
        goToAccept()
        Thread.sleep(DWELL_MS)
        clearDelivered()
        val downTime = inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_DOWN)
        inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_UP, downTime = downTime, flags = KeyEvent.FLAG_CANCELED)
        val outcome = settledOutcome()
        val up = find(CENTER, UP)
        finishInterruption("cancel", outcome, APPROVAL, up != null && up.canceled && up.focus == accept() && !repeated(),
            "no cancelled key-up was delivered")
    }

    /** Observation only: what a direction key during a press does is not decided yet, so no outcome is judged. */
    @Test fun directionalKeyDuringPress() {
        launch()
        goToAccept()
        Thread.sleep(DWELL_MS)
        clearDelivered()
        val downTime = inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_DOWN)
        tap(KeyEvent.KEYCODE_DPAD_DOWN)
        inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_UP, downTime = downTime)
        val outcome = settledOutcome()
        val down = find(CENTER, DOWN)
        val record = base("directional", outcome)
        if (down == null || down.focus != accept() || down.lower < HOLD_MS || find("KEYCODE_DPAD_DOWN", DOWN)?.focus != accept() ||
            find(CENTER, UP) == null || repeated()
        ) {
            record.inconclusive("the key sequence was not delivered on Accept")
        } else {
            record.dwell("down", down)
            record.put("status", "observed").put("reason", "reported only")
        }
        report(record)
    }

    // ------------------------------------------------------------ shared case shape

    /** A valid press is opened after the dwell, [keys] are tapped while it is held, then it is released. */
    private fun interrupted(name: String, expected: String, keys: List<Int>, holdFirstMs: Long = 0L, deliveredAsNeeded: () -> Boolean) {
        launch()
        goToAccept()
        Thread.sleep(DWELL_MS)
        clearDelivered()
        val downTime = inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_DOWN)
        Thread.sleep(holdFirstMs)
        for (key in keys) tap(key)
        inject(KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.ACTION_UP, downTime = downTime)
        val outcome = settledOutcome()
        finishInterruption(name, outcome, expected, deliveredAsNeeded() && !repeated(), "the interrupting keys were not delivered")
    }

    private fun finishInterruption(name: String, outcome: String, expected: String, asNeeded: Boolean, why: String) {
        val down = find(CENTER, DOWN)
        val record = base(name, outcome)
        if (!asNeeded || down == null || down.focus != accept() || down.lower < HOLD_MS) {
            record.inconclusive(why)
        } else {
            record.dwell("down", down)
            record.ignoredOrFailed(outcome, expected)
        }
        report(record)
    }

    private fun base(name: String, outcome: String): JSONObject =
        JSONObject().put("case", name).put("outcome", outcome).put("events", deliveredEvents())

    /** Everything the host needs to recompute a bound: each event with the Accept focus bracket in force when it arrived. */
    private fun deliveredEvents(): JSONArray = onMain {
        val events = JSONArray()
        for (e in delivered) {
            events.put(
                JSONObject().put("seq", e.seq).put("key", e.key).put("action", e.action).put("repeat", e.repeat)
                    .put("canceled", e.canceled).put("focus", e.focus).put("down_time_ms", e.downTime).put("device_id", e.device)
                    .put("focus_from_ms", e.focusFrom).put("focus_by_ms", e.focusBy)
                    .put("before_ms", e.before).put("after_ms", e.after),
            )
        }
        events
    }

    private fun JSONObject.passed() = put("status", "pass").put("reason", "delivered and as expected")
    private fun JSONObject.failed(why: String) = put("status", "fail").put("reason", why)
    private fun JSONObject.inconclusive(why: String) = put("status", "inconclusive").put("reason", why)
    private fun JSONObject.dwell(at: String, event: Delivered) =
        put("dwell", JSONObject().put("at", at).put("seq", event.seq).put("lower_ms", event.lower).put("upper_ms", event.upper))

    private fun JSONObject.ignoredOrFailed(outcome: String, expected: String) {
        if (outcome != expected) {
            failed("expected $expected")
            return
        }
        passed()
        control()
    }

    /** The positive control in the same activity: get back to a focused Accept, wait, and press once. It must link. */
    private fun JSONObject.control() {
        if (outcomeNow() == PENDING) {
            // Back into the approval: focus Review, then a real OK key.
            onMain { button(text(R.string.shell_review))!!.requestFocus() }
            tap(KeyEvent.KEYCODE_DPAD_CENTER)
            instrumentation.waitForIdleSync()
            Thread.sleep(SETTLE_MS)
        }
        if (focusNow() != accept()) goToAccept()
        Thread.sleep(DWELL_MS)
        clearDelivered()
        tap(KeyEvent.KEYCODE_DPAD_CENTER)
        val outcome = settledOutcome()
        val down = find(CENTER, DOWN)
        val lower = if (down == null || down.focus != accept()) 0L else down.lower
        put("control", JSONObject().put("outcome", outcome).put("events", deliveredEvents()))
        if (lower < HOLD_MS) inconclusive("the control press was not delivered after the dwell")
        else if (outcome != LINKED) failed("the control press was not accepted")
    }

    private fun report(record: JSONObject) {
        val bundle = Bundle()
        bundle.putString("conspect_case", record.toString())
        instrumentation.sendStatus(STATUS_CASE, bundle)
        assertNotEquals(record.toString(), "fail", record.getString("status"))
    }

    // ------------------------------------------------------------ device

    private fun launch() {
        finish()
        instrumentation.setInTouchMode(false)
        val intent = Intent(instrumentation.targetContext, FixtureShellActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK).putExtra("scenario", "approval")
        val a = instrumentation.startActivitySync(intent) as FixtureShellActivity
        activity = a
        waitFor("window focus") { onMain { a.hasWindowFocus() } }
        onMain {
            acceptFocusedFrom = -1L
            acceptFocusedBy = -1L
            record(a.window)
            a.window.decorView.viewTreeObserver.addOnGlobalFocusChangeListener(
                ViewTreeObserver.OnGlobalFocusChangeListener { _, now ->
                    val from = SystemClock.uptimeMillis()
                    if (now is Button && now.text.toString() == text(R.string.shell_accept)) {
                        acceptFocusedFrom = from
                        acceptFocusedBy = -1L
                        main.post { acceptFocusedBy = SystemClock.uptimeMillis() }
                    }
                },
            )
        }
        instrumentation.waitForIdleSync()
        Thread.sleep(SETTLE_MS)
    }

    private fun record(window: Window) {
        val inner = window.callback
        window.callback = object : Window.Callback by inner {
            override fun dispatchKeyEvent(event: KeyEvent): Boolean {
                val focus = focusNow()
                val from = acceptFocusedFrom
                val by = acceptFocusedBy
                val key = KeyEvent.keyCodeToString(event.keyCode)
                val action = if (event.action == KeyEvent.ACTION_DOWN) DOWN else UP
                val repeat = event.repeatCount
                val canceled = event.isCanceled
                val downTime = event.downTime
                val device = event.deviceId
                val before = SystemClock.uptimeMillis()
                val handled = inner.dispatchKeyEvent(event)
                delivered.add(
                    Delivered(key, action, repeat, canceled, focus, before, SystemClock.uptimeMillis(), from, by, sequence++, downTime, device),
                )
                return handled
            }
        }
    }

    private fun goToReject() {
        for (step in 1..MAX_STEPS) {
            if (focusNow() == reject() && acceptEnabled()) return
            // Reject reached before every row was covered: go back up and read on.
            tap(if (focusNow() == reject()) KeyEvent.KEYCODE_DPAD_UP else KeyEvent.KEYCODE_DPAD_DOWN)
            instrumentation.waitForIdleSync()
            Thread.sleep(SETTLE_MS)
        }
        throw AssertionError("Reject with an enabled Accept was not reached; focus is ${focusNow()}")
    }

    private fun goToAccept() {
        goToReject()
        tap(KeyEvent.KEYCODE_DPAD_RIGHT)
        waitFor("Accept focus") { focusNow() == accept() }
    }

    private fun inject(code: Int, action: Int, repeat: Int = 0, downTime: Long = 0L, flags: Int = 0): Long {
        val now = SystemClock.uptimeMillis()
        val down = if (downTime == 0L) now else downTime
        val event = KeyEvent(down, now, action, code, repeat, 0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, flags, InputDevice.SOURCE_DPAD)
        check(instrumentation.uiAutomation.injectInputEvent(event, true)) { "injection refused: ${KeyEvent.keyCodeToString(code)}" }
        return down
    }

    private fun tap(code: Int) {
        val downTime = inject(code, KeyEvent.ACTION_DOWN)
        inject(code, KeyEvent.ACTION_UP, downTime = downTime)
    }

    private fun <T> onMain(block: () -> T): T {
        var result: T? = null
        instrumentation.runOnMainSync { result = block() }
        @Suppress("UNCHECKED_CAST")
        return result as T
    }

    private fun waitFor(what: String, check: () -> Boolean) {
        val end = SystemClock.uptimeMillis() + WAIT_MS
        while (SystemClock.uptimeMillis() < end) {
            if (check()) return
            Thread.sleep(50)
        }
        throw AssertionError("timed out waiting for $what")
    }

    // Callable from either thread.
    private fun <T> read(block: () -> T): T = if (Looper.myLooper() == Looper.getMainLooper()) block() else onMain(block)

    private fun views(v: View): List<View> =
        listOf(v) + if (v is ViewGroup) (0 until v.childCount).flatMap { views(v.getChildAt(it)) } else emptyList()

    private fun text(id: Int): String = activity!!.getString(id)
    private fun accept(): String = text(R.string.shell_accept)
    private fun reject(): String = text(R.string.shell_reject)
    private fun button(label: String): Button? =
        views(activity!!.window.decorView).filterIsInstance<Button>().firstOrNull { it.text.toString() == label }

    private fun acceptEnabled(): Boolean = read { button(accept())?.isEnabled == true }

    private fun focusNow(): String = read {
        when (val v = activity?.currentFocus) {
            is Button -> v.text.toString()
            is ScrollView -> "review-panel"
            null -> "none"
            else -> v.javaClass.simpleName.ifEmpty { "view" }
        }
    }

    private fun outcomeNow(): String = read {
        val shown = views(activity!!.window.decorView).filterIsInstance<TextView>().map { it.text.toString() }
        when {
            text(R.string.shell_linked_title) in shown -> LINKED
            button(accept()) != null -> APPROVAL
            button(text(R.string.shell_review)) != null -> PENDING
            else -> "other"
        }
    }

    private fun settledOutcome(): String {
        instrumentation.waitForIdleSync()
        Thread.sleep(SETTLE_MS)
        return outcomeNow()
    }

    private fun clearDelivered() = onMain { delivered.clear() }
    private fun find(key: String, action: String): Delivered? =
        onMain { delivered.firstOrNull { it.key == key && it.action == action } }
    private fun repeated(): Boolean = onMain { delivered.any { it.repeat > 0 } }

    private companion object {
        const val HOLD_MS = PressGuard.ACCEPT_HOLD_MS
        const val DWELL_MS = 1500L
        const val CHORD_CLEAR_MS = 500L
        const val SETTLE_MS = 600L
        const val WAIT_MS = 10_000L
        const val MAX_STEPS = 30
        const val STATUS_CASE = 2
        const val CENTER = "KEYCODE_DPAD_CENTER"
        const val DOWN = "down"
        const val UP = "up"
        const val APPROVAL = "approval"
        const val PENDING = "pending"
        const val LINKED = "linked"
    }
}
