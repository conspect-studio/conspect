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
    reviewSensors(both = true, record, share, submit)
}

internal fun ActivityScenario<ShellActivity>.reviewOnlyMic(submit: (ShellActivity) -> Unit) {
    reviewSensors(both = false, record = false, share = true) { host, selection ->
        check(selection == CaptureChoice.Selection(shareMic = true))
        submit(host)
    }
}

private fun ActivityScenario<ShellActivity>.reviewSensors(both: Boolean, record: Boolean, share: Boolean,
    submit: (ShellActivity, CaptureChoice.Selection) -> Unit) {
    val ins = InstrumentationRegistry.getInstrumentation()
    var submitted = false
    onActivity { host ->
        val camera = if (both) "rear camera" else ""
        CaptureChoiceView(host, both, camera, "Test only · Local sink", "Synthetic AVD") { selection ->
            check(!submitted && selection.shareCamera == both && selection.saveCamera == both)
            check(selection.shareMic == share && selection.recordMic == record)
            submitted = true
            submit(host, selection)
        }.show()
    }
    fun View.controls(): List<View> = buildList {
        add(this@controls)
        if (this@controls is ViewGroup) repeat(childCount) { addAll(getChildAt(it).controls()) }
    }
    fun focusedClick(label: String, toggle: Boolean) {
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
                control.performClick()
                clicked = true
            }
            if (!clicked) SystemClock.sleep(50)
        }
    }
    if (both) {
        focusedClick("Share rear camera · Off", true)
        focusedClick("Save rear camera here · Off", true)
    }
    if (share) focusedClick("Share microphone · Off", true)
    if (record) focusedClick("Record microphone · Off", true)
    focusedClick(if (both) "Start sharing and recording" else "Share microphone", false)
    check(submitted)
}
