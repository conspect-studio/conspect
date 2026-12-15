package studio.conspect.cast.tv.link

import android.app.Application
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.TextView
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class ShellScreenTest {
    private fun all(v: View): List<View> =
        listOf(v) + ((v as? ViewGroup)?.let { g -> (0 until g.childCount).flatMap { all(g.getChildAt(it)) } } ?: emptyList())

    private fun texts(s: ShellScreen) = all(s.root).filterIsInstance<TextView>().map { it.text.toString() }

    private fun screen(form: FormFactor, events: MutableList<LinkEvent> = mutableListOf()) =
        ShellScreen(RuntimeEnvironment.getApplication(), form, captureAvailable = false, onReview = {}) { events += it }

    @Test fun releaseDefaultIsUnlinkedAndTruthfullyUnconfigured() {
        val s = screen(FormFactor.PHONE); s.render(LinkState(), false)
        val t = texts(s)
        assertTrue(t.any { it.contains("not available in this build") })
        assertTrue(all(s.root).filterIsInstance<Button>().isEmpty())
    }

    @Test fun approvalListsEveryRightAndAcceptStartsDisabled() {
        val st = LinkFixtures.pending()
        for (f in FormFactor.values()) {
            val s = screen(f); s.render(st, true)
            val t = texts(s).joinToString("\n")
            assertTrue(t.contains("Example Org")); assertTrue(t.contains("ops@example.test"))
            assertTrue(t.contains("Studio A")); assertTrue(t.contains("Studio B"))
            assertEquals(2, Regex("May ask to use").findAll(t).count()); assertEquals(2, Regex("Show its screens").findAll(t).count())
            val accept = all(s.root).filterIsInstance<Button>().first { it.text == "Accept" }
            assertFalse(accept.isEnabled)
            s.updateAccept(true); assertTrue(accept.isEnabled)
        }
    }

    @Test fun linkedShowsSelectorsOffAndStartDisabledWhenCaptureUnavailable() {
        val s = screen(FormFactor.TABLET); s.render(LinkFixtures.linked(), false)
        val start = all(s.root).filterIsInstance<Button>().first { it.text == "Start" }
        assertFalse(start.isEnabled)
        assertTrue(all(s.root).filterIsInstance<android.widget.Switch>().none { it.isChecked })
    }
}
