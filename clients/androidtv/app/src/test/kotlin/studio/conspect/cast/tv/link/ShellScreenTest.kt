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
            assertEquals(2, Regex("Share (camera|microphone) \\(send\\)").findAll(t).count()); assertEquals(2, Regex("Show screens \\(receive\\)").findAll(t).count())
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

    private fun key(action: Int, code: Int, flags: Int = 0, t: Long = 0, repeat: Int = 0) =
        android.view.KeyEvent(t, t, action, code, repeat, 0, 1, 0, flags, 0)

    @Test fun tvCancelledUpDoesNotAcceptButCleanPressDoes() {
        val ev = mutableListOf<LinkEvent>()
        val s = screen(FormFactor.TV, ev); s.render(LinkFixtures.reviewedAll(), true); s.updateAccept(true)
        val acc = all(s.root).filterIsInstance<Button>().first { it.text == "Accept" }
        val c = android.view.KeyEvent.KEYCODE_DPAD_CENTER
        acc.onFocusChangeListener.onFocusChange(acc, true) // the real listener, as the framework calls it
        android.os.SystemClock.setCurrentTimeMillis(android.os.SystemClock.uptimeMillis() + 1500)
        val now = android.os.SystemClock.uptimeMillis()
        acc.dispatchKeyEvent(key(android.view.KeyEvent.ACTION_DOWN, c, 0, now))
        acc.dispatchKeyEvent(key(android.view.KeyEvent.ACTION_UP, c, android.view.KeyEvent.FLAG_CANCELED, now))
        assertTrue(ev.none { it is LinkEvent.Accept })
        acc.dispatchKeyEvent(key(android.view.KeyEvent.ACTION_UP, c, 0, now)) // a stray up after cancel
        assertTrue(ev.none { it is LinkEvent.Accept })
        acc.dispatchKeyEvent(key(android.view.KeyEvent.ACTION_DOWN, c, 0, now))
        acc.dispatchKeyEvent(key(android.view.KeyEvent.ACTION_UP, c, 0, now))
        assertEquals(1, ev.count { it is LinkEvent.Accept })
    }

    @Test fun maximalLabelAndIdInShortViewportCanBeFullyReadAndAccepted() {
        val label = "L".repeat(256); val id = "I".repeat(256)
        val o = Offer("a", "ops@example.test", "Org", listOf(InstanceOffer(id, label, setOf(Right.SCREEN, Right.CAMERA, Right.MICROPHONE))))
        RuntimeEnvironment.setFontScale(2f)
        var st = LinkState(offer = o)
        lateinit var s: ShellScreen
        s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, false, {}) { e ->
            st = LinkMachine.reduce(st, e).state; s.updateAccept(st.canAccept)
        }
        s.render(st, true)
        val scroll = s.root.getChildAt(0) as android.widget.ScrollView
        val w = 400; val h = 300
        s.root.measure(View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY))
        s.root.layout(0, 0, w, h)
        val body = scroll.getChildAt(0) as ViewGroup
        val total = body.height
        assertTrue("content must exceed the viewport", total > scroll.height)
        val text = all(body).filterIsInstance<TextView>().map { it.text.toString() }.joinToString("\n")
        assertTrue(text.contains(label) && text.contains(id)) // never truncated
        assertFalse(st.canAccept)
        // Jump straight to the end: tall rows were skipped, so Accept stays disabled.
        scroll.scrollTo(0, total - scroll.height)
        assertFalse(st.canAccept)
        // Walk back up and then through in half-viewport steps: every row is then fully seen.
        var y = 0
        while (y <= total) { scroll.scrollTo(0, y); y += scroll.height / 2 }
        scroll.scrollTo(0, total - scroll.height)
        assertTrue(st.canAccept)
    }

    @Test fun systemBarCutoutAndGestureInsetsBecomePadding() {
        val s = screen(FormFactor.PHONE); s.render(LinkFixtures.linked(), false)
        val ins = android.view.WindowInsets.Builder()
            .setInsets(android.view.WindowInsets.Type.systemBars(), android.graphics.Insets.of(0, 90, 0, 60))
            .setInsets(android.view.WindowInsets.Type.displayCutout(), android.graphics.Insets.of(30, 120, 0, 0))
            .build()
        s.applyInsets(ins)
        assertTrue(s.root.paddingTop >= 120); assertTrue(s.root.paddingBottom >= 60); assertTrue(s.root.paddingLeft >= 30)
    }

    @Test fun phoneActionsArePinnedStackedAndFullWidthAt200Percent() {
        RuntimeEnvironment.setFontScale(2f)
        val s = screen(FormFactor.PHONE); s.render(LinkFixtures.pending(), true)
        s.root.measure(View.MeasureSpec.makeMeasureSpec(360, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(640, View.MeasureSpec.EXACTLY))
        s.root.layout(0, 0, 360, 640)
        val buttons = all(s.root).filterIsInstance<Button>()
        assertEquals(2, buttons.size)
        val bar = buttons[0].parent as View
        assertTrue("actions are inside the viewport", bar.bottom <= 640 - s.root.paddingBottom)
        for (b in buttons) assertEquals("full width", (bar as ViewGroup).width - bar.paddingLeft - bar.paddingRight, b.width)
        assertTrue("Reject precedes Accept", buttons[0].text == "Reject" && buttons[1].text == "Accept")
    }

    @Test fun forgetNamesExactDestinationsAndExpiryAndCancelIsFirst() {
        val s = screen(FormFactor.PHONE); s.render(LinkFixtures.linked(), false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Forget this link" }.performClick()
        val d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        val msg = d.findViewById<TextView>(android.R.id.message).text.toString()
        assertTrue(msg.contains("Studio A (inst-a)") && msg.contains("Studio B (inst-b)"))
        assertTrue(msg.contains("expire") && msg.contains("dashboard"))
        assertEquals("Cancel", d.getButton(android.app.AlertDialog.BUTTON_NEGATIVE).text.toString())
    }

    @Test fun clearBlockSaysNoSensorOpensAndOnlyLaterExplicitStartMayAsk() {
        val st = LinkFixtures.linked().copy(denied = setOf(LinkFixtures.camera))
        val s = screen(FormFactor.PHONE); s.render(st, false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Clear block" }.performClick()
        val msg = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog().findViewById<TextView>(android.R.id.message).text.toString()
        assertTrue(msg.contains("No camera or microphone opens") && msg.contains("explicit Start") && msg.contains("Settings"))
    }
}
