package studio.conspect.cast.tv.iso.ui

import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.Switch
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Test
import studio.conspect.cast.tv.link.ShellActivity

/** Native controls only. No recorder, device grant, destination or network. */
class CaptureChoiceInstrumentedTest {
    private fun children(root: View): List<View> = buildList {
        add(root)
        if (root is ViewGroup) repeat(root.childCount) { addAll(children(root.getChildAt(it))) }
    }

    @Test fun staleStartCannotApplyNewMicrophoneChoice() {
        ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
            val seen = mutableListOf<CaptureChoice.Selection>()
            scenario.onActivity { host ->
                CaptureChoiceView(host, true, "rear camera", "Test destination", "Test space") { seen.add(it) }.show()
            }
            val instrumentation = InstrumentationRegistry.getInstrumentation()
            instrumentation.waitForIdleSync()
            scenario.onActivity { host ->
                fun controls() = children(host.window.decorView)
                fun start() = controls().filterIsInstance<Button>().single { it.text == "Start sharing and recording" }
                val toggles = controls().filterIsInstance<Switch>()
                check(toggles.size == 4 && toggles.none { it.isChecked } && !start().isEnabled)
                toggles[0].performClick()
                check(!start().isEnabled)
                toggles[2].performClick()
                val stale = start()
                check(stale.isEnabled)
                toggles[1].performClick()
                stale.performClick()
                check(seen.isEmpty())
            }
            instrumentation.waitForIdleSync()
            scenario.onActivity { host ->
                val controls = children(host.window.decorView)
                val start = controls.filterIsInstance<Button>().single { it.text == "Start sharing and recording" }
                start.performClick(); start.performClick()
                check(seen == listOf(CaptureChoice.Selection(true, true, true, false)))
                check(controls.filterIsInstance<Switch>().none { it.isChecked || it.isEnabled })
            }
        }
    }
}
