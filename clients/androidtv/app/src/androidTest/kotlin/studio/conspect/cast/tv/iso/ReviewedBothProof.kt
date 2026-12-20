package studio.conspect.cast.tv.iso

import android.os.SystemClock
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.Switch
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import studio.conspect.cast.tv.iso.ui.CaptureChoice
import studio.conspect.cast.tv.iso.ui.CaptureChoiceView
import studio.conspect.cast.tv.link.ShellActivity

/** For the synthetic sensor journeys only. Submit synchronously inside the native click,
 * not from a saved selection or the instrumentation thread. */
internal fun ActivityScenario<ShellActivity>.reviewBoth(record: Boolean, share: Boolean,
    submit: (ShellActivity, CaptureChoice.Selection) -> Unit) {
    reviewSensors(CaptureChoice.Selection(true, share, true, record), submit)
}

internal fun ActivityScenario<ShellActivity>.reviewOnlyMic(submit: (ShellActivity) -> Unit) {
    reviewSensors(CaptureChoice.Selection(shareMic = true)) { host, _ -> submit(host) }
}

internal fun ActivityScenario<ShellActivity>.reviewOnlyCamera(submit: (ShellActivity) -> Unit) {
    reviewSensors(CaptureChoice.Selection(shareCamera = true)) { host, _ -> submit(host) }
}

internal fun ActivityScenario<ShellActivity>.reviewShareOnly(submit: (ShellActivity) -> Unit) {
    reviewSensors(CaptureChoice.Selection(shareCamera = true, shareMic = true)) { host, _ -> submit(host) }
}

private fun ActivityScenario<ShellActivity>.reviewSensors(expected: CaptureChoice.Selection,
    submit: (ShellActivity, CaptureChoice.Selection) -> Unit) {
    var submitted = false
    onActivity { host ->
        val camera = if (expected.shareCamera) "rear camera" else ""
        CaptureChoiceView(host, expected.saveCamera, camera, "Test only · Local sink", "Synthetic AVD") { selection ->
            check(!submitted && selection == expected)
            submitted = true
            submit(host, selection)
        }.show()
    }
    if (expected.shareCamera) clickVisible("Share rear camera · Off", true)
    if (expected.saveCamera) clickVisible("Save rear camera here · Off", true)
    if (expected.shareMic) clickVisible("Share microphone · Off", true)
    if (expected.recordMic) clickVisible("Record microphone · Off", true)
    clickVisible(when {
        expected.saveCamera -> "Start sharing and recording"
        expected.shareCamera && expected.shareMic -> "Share camera and microphone"
        expected.shareCamera -> "Share camera"
        else -> "Share microphone"
    }, false)
    check(submitted)
}

// CompoundButton toggles before dispatching a click. Without an OnClickListener the
// return value can be false even though the checked-change callback already ran.
internal fun Switch.clickChoiceOnce() {
    check(isEnabled && isClickable && isShown)
    val before = isChecked
    val label = text.toString().removeSuffix(if (before) " · On" else " · Off")
    check(label != text.toString())
    performClick()
    check(isChecked != before && text.toString() == label + (if (before) " · Off" else " · On"))
}

internal fun ActivityScenario<ShellActivity>.clickVisible(label: String, toggle: Boolean = false) {
    val ins = InstrumentationRegistry.getInstrumentation()
    fun View.controls(): List<View> = buildList {
        add(this@controls)
        if (this@controls is ViewGroup) repeat(childCount) { addAll(getChildAt(it).controls()) }
    }
    run {
        val deadline = SystemClock.elapsedRealtime() + 8_000
        var clicked = false
        while (!clicked) {
            check(SystemClock.elapsedRealtime() < deadline) { "Control unavailable: $label" }
            ins.waitForIdleSync()
            onActivity { host ->
                val root = host.window.decorView
                if (!root.hasWindowFocus()) return@onActivity
                val control = root.controls().filterIsInstance<Button>().single { it.text.toString() == label }
                if (!control.isLaidOut || !control.isShown) return@onActivity
                check(control.isEnabled && (control is Switch) == toggle)
                if (control is Switch) check(!control.isChecked)
                val bounds = android.graphics.Rect(0, 0, control.width, control.height)
                if (control.requestRectangleOnScreen(bounds, true)) return@onActivity
                check(control.getGlobalVisibleRect(bounds) && bounds.height() == control.height && bounds.width() == control.width)
                if (control is Switch) control.clickChoiceOnce() else check(control.performClick())
                clicked = true
            }
            if (!clicked) SystemClock.sleep(50)
        }
    }
}
