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

    @Test fun identicalLabelsShowDistinguishingIdsAndIdentitiesAreWhole() {
        val long = "Org " + "n".repeat(200)
        val o = Offer("a", "ops@example.test", long, listOf(
            InstanceOffer("id-1", "Studio", setOf(Right.SCREEN)), InstanceOffer("id-2", "Studio", setOf(Right.SCREEN))))
        val s = screen(FormFactor.PHONE); s.render(LinkState(offer = o), true)
        val t = texts(s).joinToString("\n")
        assertTrue(t.contains("ID: id-1")); assertTrue(t.contains("ID: id-2")); assertTrue(t.contains(long))
    }

    @Test fun startNamesTheExactSelectedDestination() {
        val st = LinkMachine.reduce(LinkFixtures.linked(), LinkEvent.Select(LinkFixtures.camera, true)).state
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) {}
        s.render(st, false)
        val start = all(s.root).filterIsInstance<Button>().first { it.text.startsWith("Start") }
        assertTrue(start.text.contains("Studio A") && start.text.contains("inst-a")); assertTrue(start.isEnabled)
    }

    @Test fun forgetAsksFirstWithCancelAndOnlyThenEmits() {
        val ev = mutableListOf<LinkEvent>()
        val s = screen(FormFactor.PHONE, ev); s.render(LinkFixtures.linked(), false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Forget this link" }.performClick()
        assertTrue(ev.isEmpty())
        val d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        assertTrue(d.isShowing)
        d.getButton(android.app.AlertDialog.BUTTON_NEGATIVE).performClick()
        assertTrue(ev.isEmpty())
    }

    @Test fun tvAcceptIgnoresPlatformClickKeysAndSpace() {
        val ev = mutableListOf<LinkEvent>()
        val s = screen(FormFactor.TV, ev); s.render(LinkFixtures.reviewedAll(), true); s.updateAccept(true)
        val acc = all(s.root).filterIsInstance<Button>().first { it.text == "Accept" }
        acc.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_SPACE))
        acc.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_SPACE))
        acc.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_DPAD_CENTER))
        acc.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_DPAD_CENTER))
        assertTrue(ev.none { it is LinkEvent.Accept })
    }
}
