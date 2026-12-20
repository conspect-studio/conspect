package studio.conspect.cast.tv.iso.ui

import android.app.Activity
import android.app.Application
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.Switch
import android.widget.TextView
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w390dp-h840dp-port")
class CaptureChoiceViewTest {
    private fun View.tree(): Sequence<View> = sequence {
        yield(this@tree)
        if (this@tree is ViewGroup) for (i in 0 until childCount) yieldAll(getChildAt(i).tree())
    }

    @Test fun pauseCancelsEvenBeforeWindowFocusChanges() = verifyInvalidation { lifecycle ->
        lifecycle.pause().resume().windowFocusChanged(true)
    }

    @Test fun replacingThePanelPermanentlyRetiresItsChoices() = verifyInvalidation { lifecycle ->
        lifecycle.get().setContentView(TextView(lifecycle.get()))
    }

    @Test fun lossOfWindowFocusNeedsFreshReview() = verifyInvalidation { lifecycle ->
        lifecycle.windowFocusChanged(false).windowFocusChanged(true)
    }

    private fun verifyInvalidation(event: (org.robolectric.android.controller.ActivityController<Activity>) -> Unit) {
        val lifecycle = Robolectric.buildActivity(Activity::class.java).setup().windowFocusChanged(true)
        val host = lifecycle.get()
        val panel = CaptureChoiceView(host, true, "rear camera", "Destination", "6 GB free") { fail("stale choice") }
        panel.show()
        val views = host.window.decorView.tree()
        val switches = views.filterIsInstance<Switch>().toList()
        assertEquals(4, switches.size)
        switches.forEach { it.performClick() }
        val button = views.filterIsInstance<Button>().single { it.text == "Start sharing and recording" }
        assertTrue(button.isEnabled)
        event(lifecycle)
        assertFalse(button.isEnabled)
        assertTrue(switches.none { it.isChecked || it.isEnabled })
        button.performClick()
        assertThrows(IllegalStateException::class.java) { panel.show() }
        lifecycle.pause().stop().destroy()
    }

    @Test fun namedControlsSubmitOnlyTheChosenDestinationsEvenAfterStaleClicks() {
        val lifecycle = Robolectric.buildActivity(Activity::class.java).setup().windowFocusChanged(true)
        val host = lifecycle.get()
        val seen = mutableListOf<CaptureChoice.Selection>()
        val views = host.window.decorView.tree()
        fun toggle(label: String) = views.filterIsInstance<Switch>().single { it.text.toString() == "$label · Off" }.performClick()
        fun start() = views.filterIsInstance<Button>().single { it.text.toString() == "Start sharing and recording" }
        for (send in listOf(false, true)) for (record in listOf(false, true)) {
            CaptureChoiceView(host, true, "rear camera", "Destination", "Test space") { seen.add(it) }.show()
            toggle("Share rear camera")
            assertFalse(start().isEnabled)
            toggle("Save rear camera here")
            val stale = start()
            if (send) toggle("Share microphone")
            if (record) toggle("Record microphone")
            if (send || record) stale.performClick()
            assertTrue(seen.isEmpty())
            val submit = start()
            submit.performClick(); submit.performClick()
            assertEquals(listOf(CaptureChoice.Selection(true, send, true, record)), seen)
            seen.clear()
        }
        lifecycle.pause().stop().destroy()
    }

    @Test fun micOnlyWorksWithoutCameraAndCanSubmitExactlyOnce() {
        val lifecycle = Robolectric.buildActivity(Activity::class.java).setup().windowFocusChanged(true)
        val host = lifecycle.get()
        val seen = mutableListOf<CaptureChoice.Selection>()
        CaptureChoiceView(host, false, "", "Destination", "") { seen.add(it) }.show()
        val views = host.window.decorView.tree()
        val mic = views.filterIsInstance<Switch>().single()
        assertFalse(mic.isChecked)
        mic.performClick()
        val button = views.filterIsInstance<Button>().single { it.text == "Share microphone" }
        button.performClick(); button.performClick()
        assertEquals(listOf(CaptureChoice.Selection(shareMic = true)), seen)
        assertFalse(mic.isChecked || mic.isEnabled)
        lifecycle.pause().stop().destroy()
    }
}
