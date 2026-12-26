package studio.conspect.cast.tv.link

import android.app.Application
import android.content.Intent
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35])
class OfflineEntryTest {
    private fun buttons(view: View): List<Button> = when (view) {
        is Button -> listOf(view)
        is ViewGroup -> (0 until view.childCount).flatMap { buttons(view.getChildAt(it)) }
        else -> emptyList()
    }

    @Test fun untrustedLauncherExtrasNeverStartOrConfigureCapture() {
        val activity = Robolectric.buildActivity(ShellActivity::class.java,
            Intent().putExtra("record", true).putExtra("microphone", true)).setup().get()
        val shell = shadowOf(activity)
        assertNull(shell.nextStartedActivity)
        // Exactly two entries on a phone: the offline ISO and the connected flow's sign-in (#1070). Neither starts
        // anything until tapped (asserted above); the ISO one is checked here.
        val all = buttons(activity.findViewById(android.R.id.content))
        assertEquals(listOf("Sign in to go live", "Record ISO offline").sorted(), all.map { it.text.toString() }.sorted())
        val entry = all.single { it.text.toString() == "Record ISO offline" }
        assertTrue(entry.performClick())
        val setup = requireNotNull(shell.nextStartedActivity)
        assertEquals("studio.conspect.cast.tv.iso.ui.IsoActivity", setup.component?.className)
        assertNull(setup.extras)
        assertNull(setup.data)
        assertNull(shell.nextStartedActivity)
    }

    @Test fun tvHasNoRecordingEntry() {
        val activity = Robolectric.buildActivity(ShellActivity::class.java).setup().get()
        val screen = ShellScreen(activity, FormFactor.TV, false, {}) {}
        screen.render(LinkState(), false)
        assertTrue(buttons(screen.root).isEmpty())
    }
}
