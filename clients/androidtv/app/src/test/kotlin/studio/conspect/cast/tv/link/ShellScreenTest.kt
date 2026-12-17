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
        val start = all(s.root).filterIsInstance<Button>().first { it.text == "Start" }
        assertTrue(start.isEnabled)
        val t = texts(s).joinToString("\n")
        assertTrue(t.contains("WILL SHARE TO") && t.contains("Studio A") && t.contains("ID: inst-a"))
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
        val scroll = scrollOf(s.root)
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
        assertTrue(s.root.paddingTop >= 120); assertTrue(s.safe.bottom >= 60); assertTrue(s.safe.left >= 30)
        assertTrue(s.root.getChildAt(0).paddingLeft >= 30)
    }

    @Test fun phoneActionsArePinnedStackedAndFullWidthAt200Percent() {
        RuntimeEnvironment.setFontScale(2f)
        val s = screen(FormFactor.PHONE); s.render(LinkFixtures.pending(), true)
        s.root.measure(View.MeasureSpec.makeMeasureSpec(360, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(640, View.MeasureSpec.EXACTLY))
        s.root.layout(0, 0, 360, 640)
        val buttons = all(s.root).filterIsInstance<Button>()
        assertEquals(2, buttons.size)
        val bar = buttons[0].parent as View
        assertTrue("actions are inside the viewport", bar.bottom <= 640)
        for (b in buttons) assertEquals("full width", (bar as ViewGroup).width, b.width)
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
        val cancel = d.getButton(android.app.AlertDialog.BUTTON_NEGATIVE); val ok = d.getButton(android.app.AlertDialog.BUTTON_POSITIVE)
        val row = cancel.parent as ViewGroup
        assertTrue("Cancel is laid out and focused before the action, not by platform order", row.indexOfChild(cancel) < row.indexOfChild(ok))
        assertEquals(ok.id, cancel.nextFocusRightId)
    }

    @Test fun clearBlockSaysNoSensorOpensAndOnlyLaterExplicitStartMayAsk() {
        val st = LinkFixtures.linked().copy(denied = setOf(LinkFixtures.camera))
        val s = screen(FormFactor.PHONE); s.render(st, false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Clear block" }.performClick()
        val msg = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog().findViewById<TextView>(android.R.id.message).text.toString()
        assertTrue(msg.contains("No camera or microphone opens") && msg.contains("explicit Start") && msg.contains("Settings"))
    }

    @Test fun activeSourceNeverSaysNotRunning() {
        var st = LinkMachine.reduce(LinkFixtures.linked(), LinkEvent.Select(LinkFixtures.camera, true)).state
        st = LinkMachine.reduce(st, LinkEvent.Start("inst-a", true)).state
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) {}; s.render(st, false)
        val t = texts(s).joinToString("\n")
        assertTrue(t.contains("is sharing to this destination now")); assertFalse(t.contains("not running"))
        assertTrue(t.contains("Sharing Camera to Studio A (inst-a)"))
    }

    @Test fun maximalDestinationIsCompleteInScrollAndStartIsShortAndPinned200() {
        RuntimeEnvironment.setFontScale(2f)
        val label = "L".repeat(256); val id = "I".repeat(256)
        val inst = InstanceOffer(id, label, setOf(Right.SCREEN, Right.CAMERA))
        val st = LinkState(grant = Grant("a@example.test", "Org", listOf(inst)),
            inventory = LinkFixtures.inventory, selected = setOf(SourceKey(id, SourceKind.CAMERA)))
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) {}; s.render(st, false)
        s.root.measure(View.MeasureSpec.makeMeasureSpec(320, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(480, View.MeasureSpec.EXACTLY))
        s.root.layout(0, 0, 320, 480)
        val start = all(s.root).filterIsInstance<Button>().first { it.text == "Start" }
        assertTrue("short action stays inside the screen", (start.parent as View).bottom <= 480)
        val scroll = scrollOf(s.root)
        val t = all(scroll).filterIsInstance<TextView>().map { it.text.toString() }
        assertTrue(t.any { it.contains("WILL SHARE TO") && it.contains(label) && it.contains(id) })
    }

    @Test fun switchShowsADistinctFocusRingOnItsCard() {
        val s = screen(FormFactor.TV); s.render(LinkFixtures.linked(), false)
        val sw = all(s.root).filterIsInstance<android.widget.Switch>().first()
        assertTrue(sw.isFocusable)
        sw.background.state = intArrayOf(android.R.attr.state_focused); val focused = sw.background.current
        sw.background.state = intArrayOf(); val plain = sw.background.current
        assertTrue(focused !== plain)
    }

    @Test fun confirmationPositiveButtonMeetsContrastAndCancelIsFirst() {
        val s = screen(FormFactor.PHONE); s.render(LinkFixtures.linked(), false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Forget this link" }.performClick()
        val d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        val ok = d.getButton(android.app.AlertDialog.BUTTON_POSITIVE)
        assertEquals(ShellScreen.ON_PRIMARY, ok.currentTextColor)
        assertTrue(Contrast.ratio(ShellScreen.ON_PRIMARY, ShellScreen.PRIMARY) >= 4.5)
        assertTrue(Contrast.ratio(ShellScreen.FG, ShellScreen.CARD) >= 4.5)
        assertTrue(Contrast.ratio(ShellScreen.MUTED, ShellScreen.CARD) >= 4.5)
        assertTrue(Contrast.ratio(ShellScreen.ACCENT, ShellScreen.BG) >= 4.5)
    }

    private fun selectedLong(): Pair<LinkState, InstanceOffer> {
        val inst = InstanceOffer("I".repeat(256), "L".repeat(256), setOf(Right.SCREEN, Right.CAMERA))
        return LinkState(grant = Grant("a@example.test", "Org", listOf(inst)), inventory = LinkFixtures.inventory,
            selected = setOf(SourceKey(inst.id, SourceKind.CAMERA))) to inst
    }

    @Test fun startOpensCancelFirstConfirmationAndEmitsNothingOnCancelOrChange() {
        RuntimeEnvironment.setFontScale(2f)
        val ev = mutableListOf<LinkEvent>()
        val (st, inst) = selectedLong()
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) { ev += it }; s.render(st, false)
        val start = all(s.root).filterIsInstance<Button>().first { it.text == "Start" }
        assertTrue(start.contentDescription.toString().contains(inst.label) && start.contentDescription.toString().contains(inst.id))
        start.performClick()
        assertTrue(ev.isEmpty())
        val d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        assertTrue(d.isShowing)
        val ok = d.getButton(android.app.AlertDialog.BUTTON_POSITIVE)
        val msg = all(d.window!!.decorView).filterIsInstance<TextView>().joinToString("\n") { it.text }
        assertTrue(msg.contains(inst.label) && msg.contains(inst.id) && msg.contains("Camera"))
        d.getButton(android.app.AlertDialog.BUTTON_NEGATIVE).performClick()
        assertTrue(ev.isEmpty())
        // A rebuild (state change) closes any open confirmation without an effect.
        start.performClick(); val d2 = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        s.render(st.copy(selected = emptySet()), false)
        assertFalse(d2.isShowing); assertTrue(ev.isEmpty())
        assertFalse(ok.isEnabled)
    }

    @Test fun confirmedStartCommitsOnlyForTheShownSelection() {
        val ev = mutableListOf<LinkEvent>()
        val st = LinkMachine.reduce(LinkFixtures.linked(), LinkEvent.Select(LinkFixtures.camera, true)).state
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) { ev += it }; s.render(st, false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Start" }.performClick()
        val d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        val ok = d.getButton(android.app.AlertDialog.BUTTON_POSITIVE)
        // Short body: fully visible on layout, so the final action becomes available.
        val sv = targetScroll(d)
        sv.measure(View.MeasureSpec.makeMeasureSpec(600, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(900, View.MeasureSpec.EXACTLY))
        sv.layout(0, 0, 600, 900); sv.viewTreeObserver.dispatchOnGlobalLayout()
        assertTrue(ok.isEnabled)
        ok.performClick(); org.robolectric.shadows.ShadowLooper.idleMainLooper()
        assertEquals(listOf<LinkEvent>(LinkEvent.Start("inst-a", true)), ev)
    }

    @Test fun confirmationFinalActionNeedsTheWholeTargetViewed() {
        RuntimeEnvironment.setFontScale(2f)
        val (st, _) = selectedLong()
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) {}; s.render(st, false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Start" }.performClick()
        val d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        val ok = d.getButton(android.app.AlertDialog.BUTTON_POSITIVE)
        val sv = targetScroll(d)
        sv.measure(View.MeasureSpec.makeMeasureSpec(320, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(60, View.MeasureSpec.EXACTLY))
        sv.layout(0, 0, 320, 60); sv.viewTreeObserver.dispatchOnGlobalLayout()
        val total = sv.getChildAt(0).height
        assertTrue("total=$total", total > 60); assertFalse(ok.isEnabled)
        sv.scrollTo(0, total) // jumping to the end skips the target's top
        assertFalse(ok.isEnabled)
        var y = 0; while (y <= total) { sv.scrollTo(0, y); y += 60 }
        assertTrue(ok.isEnabled)
    }

    private fun lay(sv: android.widget.ScrollView, w: Int, h: Int) {
        sv.measure(View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY))
        sv.layout(0, 0, w, h); sv.viewTreeObserver.dispatchOnGlobalLayout()
    }

    @Test fun resizeLosesCreditAndSkippedRowsDoNotRecover() {
        RuntimeEnvironment.setFontScale(2f)
        val (st, _) = selectedLong()
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) {}; s.render(st, false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Start" }.performClick()
        val d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        val ok = d.getButton(android.app.AlertDialog.BUTTON_POSITIVE); val sv = targetScroll(d)
        lay(sv, 320, 60)
        var y = 0; val total = sv.getChildAt(0).height
        while (y <= total) { sv.scrollTo(0, y); y += 30 }
        assertTrue(ok.isEnabled)
        lay(sv, 320, 50) // real resize: old evidence no longer describes what is on screen
        assertFalse("credit lost on resize", ok.isEnabled)
        sv.scrollTo(0, sv.getChildAt(0).height)
        assertFalse("jump to end recovers nothing", ok.isEnabled)
        y = 0; while (y <= sv.getChildAt(0).height) { sv.scrollTo(0, y); y += 25 }
        assertTrue("restored only by new full evidence", ok.isEnabled)
        lay(sv, 320, 45); assertFalse(ok.isEnabled) // reversible
    }

    @Test fun clickQueuedBeforeResizeIsRejectedAfterwardsButValidCurrentCaseEmitsOnce() {
        RuntimeEnvironment.setFontScale(2f)
        val ev = mutableListOf<LinkEvent>()
        val (st, _) = selectedLong()
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) { ev += it }; s.render(st, false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Start" }.performClick()
        val d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        val ok = d.getButton(android.app.AlertDialog.BUTTON_POSITIVE); val sv = targetScroll(d)
        lay(sv, 320, 60)
        var y = 0; while (y <= sv.getChildAt(0).height) { sv.scrollTo(0, y); y += 30 }
        assertTrue(ok.isEnabled) // selected/queued: the user pressed while it was valid...
        // ...then the layout changes without any layout callback having run yet.
        sv.measure(View.MeasureSpec.makeMeasureSpec(320, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(45, View.MeasureSpec.EXACTLY))
        sv.layout(0, 0, 320, 45)
        ok.performClick() // the queued click runs now
        assertTrue(ev.isEmpty()); assertFalse(ok.isEnabled); assertTrue(d.isShowing)
        // Valid current case: read everything in the current layout, then exactly one Start.
        y = 0; while (y <= sv.getChildAt(0).height) { sv.scrollTo(0, y); y += 20 }
        sv.viewTreeObserver.dispatchOnGlobalLayout()
        assertTrue(ok.isEnabled)
        ok.performClick(); ok.performClick()
        assertEquals(1, ev.count { it is LinkEvent.Start })
    }

    @Test fun queuedOkAfterReRenderWithSameIdsEmitsNothing() {
        val ev = mutableListOf<LinkEvent>()
        val st = LinkMachine.reduce(LinkFixtures.linked(), LinkEvent.Select(LinkFixtures.camera, true)).state
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) { ev += it }; s.render(st, false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Start" }.performClick()
        val d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        val ok = d.getButton(android.app.AlertDialog.BUTTON_POSITIVE); lay(targetScroll(d), 600, 900)
        assertTrue(ok.isEnabled)
        val queued = Runnable { ok.performClick() } // a click already in flight when the screen is replaced
        s.render(st, false) // identical IDs and sources, new render generation
        queued.run()
        assertTrue(ev.isEmpty())
        // Replaced by a second dialog: the stale first one cannot commit either, and the second commits once.
        all(s.root).filterIsInstance<Button>().first { it.text == "Start" }.performClick()
        val d2 = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        lay(targetScroll(d2), 600, 900)
        ok.performClick(); assertTrue(ev.isEmpty())
        d2.getButton(android.app.AlertDialog.BUTTON_POSITIVE).performClick()
        d2.getButton(android.app.AlertDialog.BUTTON_POSITIVE).performClick()
        assertEquals(1, ev.count { it is LinkEvent.Start })
    }

    @Test fun phoneGroupsEachInstanceWithItsRightsInOneCardKeepingPerLineEvidence() {
        val s = screen(FormFactor.PHONE); s.render(LinkFixtures.pending(), true)
        val tagged = all(s.root).filter { it.tag is ReviewItem }
        assertEquals(LinkFixtures.offer.reviewItems().toSet(), tagged.map { it.tag as ReviewItem }.toSet())
        val a = tagged.first { (it.tag as ReviewItem).key == "inst-a" }.parent as ViewGroup
        assertEquals(3, all(a).count { (it.tag as? ReviewItem)?.kind == ReviewKind.RIGHT })
    }

    @Test fun disabledAcceptIsReadableAndItsReasonSitsInThePinnedBar() {
        val s = screen(FormFactor.PHONE); s.render(LinkFixtures.pending(), true)
        val accept = all(s.root).filterIsInstance<Button>().first { it.text == "Accept" }
        assertFalse(accept.isEnabled)
        assertTrue(Contrast.ratio(ShellScreen.DISABLED_TEXT, ShellScreen.DISABLED_FILL) >= 4.5)
        assertEquals(ShellScreen.DISABLED_TEXT, accept.textColors.getColorForState(intArrayOf(-android.R.attr.state_enabled), 0))
        assertTrue(all(accept.parent.parent as ViewGroup).filterIsInstance<TextView>().any { it.text.toString().contains("Accept turns on once") })
    }

    @Test fun actionBarSpansFullWidthWhileContentIsInset() {
        val s = screen(FormFactor.PHONE); s.render(LinkFixtures.pending(), true)
        s.applyInsets(android.view.WindowInsets.Builder().setInsets(android.view.WindowInsets.Type.systemBars(), android.graphics.Insets.of(20, 40, 20, 70)).build())
        assertEquals(0, s.root.paddingLeft)
        assertTrue(s.root.getChildAt(s.root.childCount - 1).paddingBottom >= 70)
    }

    @Test fun unconfiguredEmptyStateHasIdentityAndNoControls() {
        val s = screen(FormFactor.TV); s.render(LinkState(), false)
        val t = texts(s).joinToString("\n")
        assertTrue(t.contains("Conspect") && t.contains("Linking is not available in this build yet."))
        assertTrue(all(s.root).filterIsInstance<Button>().isEmpty())
    }

    @Test fun tvApprovalHasFixedBrandHeaderAndPinnedActionsOutsideTheScroller() {
        val s = screen(FormFactor.TV); s.render(LinkFixtures.pending(), true)
        assertEquals(3, s.root.childCount) // header, scroller, action bar
        val scroller = scrollOf(s.root)
        val header = s.root.getChildAt(0)
        assertTrue(all(header).filterIsInstance<TextView>().any { it.text.toString() == "Approve this link?" })
        assertTrue(all(header).filterIsInstance<TextView>().any { it.text.toString() == "Conspect" })
        assertTrue("actions are not inside the scroller", all(scroller).filterIsInstance<Button>().isEmpty())
        val tagged = all(s.root).filter { it.tag is ReviewItem }
        assertEquals(LinkFixtures.offer.reviewItems().toSet(), tagged.map { it.tag as ReviewItem }.toSet())
        assertEquals(listOf("Reject", "Accept"), all(s.root).filterIsInstance<Button>().map { it.text.toString() })
        assertTrue(texts(s).any { it.contains("Accept turns on once") })
    }

    @Test fun phoneAndTabletApprovalReuseTheBrandHeader() {
        for (f in listOf(FormFactor.PHONE, FormFactor.TABLET)) {
            val s = screen(f); s.render(LinkFixtures.pending(), true)
            assertTrue(texts(s).contains("Conspect"))
        }
    }

    @Test fun enablingAcceptKeepsTheFooterSlotAndSwitchesToATruthfulReadyLabel() {
        val s = screen(FormFactor.PHONE); s.render(LinkFixtures.pending(), true)
        layoutAll(s, 400, 800)
        val bar = s.root.getChildAt(s.root.childCount - 1); val before = bar.height
        s.updateAccept(true); layoutAll(s, 400, 800)
        assertEquals(before, bar.height)
        fun shown(x: String) = all(s.root).filterIsInstance<TextView>().first { it.text.toString().contains(x) }.visibility == View.VISIBLE
        assertTrue(shown("Accept is ready") && !shown("Accept turns on once"))
        s.updateAccept(false)
        assertTrue(!shown("Accept is ready") && shown("Accept turns on once"))
    }

    private fun layoutAll(s: ShellScreen, w: Int, h: Int) {
        s.root.measure(View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY))
        s.root.layout(0, 0, w, h)
    }
    @Test fun simulatedActiveStatusSaysNoMediaWhileRealStatusDoesNot() {
        val sharing = LinkFixtures.linked().copy(active = ActiveShare("inst-a", setOf(SourceKind.MICROPHONE)))
        val sim = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}, simulated = true) {}; sim.render(sharing, false)
        assertTrue(texts(sim).any { it.contains("SIMULATED") && it.contains("no media is captured") })
        val real = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) {}; real.render(sharing, false)
        assertTrue(texts(real).none { it.contains("SIMULATED") })
    }

    @Test fun tvDialogCancelTakesFocusEvenInTouchMode() {
        val s = screen(FormFactor.TV); s.render(LinkFixtures.linked(), false)
        all(s.root).filterIsInstance<Button>().first { it.text == "Forget this link" }.performClick()
        val cancel = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog().getButton(android.app.AlertDialog.BUTTON_NEGATIVE)
        assertTrue(cancel.isFocusableInTouchMode)
    }

    @Test @org.robolectric.annotation.Config(qualifiers = "w960dp-h540dp-land-television-xhdpi")
    fun everyTvTextOnA1080pScreenIsAtLeast30Px() {
        for ((state, reviewing) in listOf(LinkFixtures.pending() to true, LinkFixtures.linked() to false, LinkState() to false)) {
            val s = screen(FormFactor.TV); s.render(state, reviewing)
            for (v in all(s.root).filterIsInstance<TextView>()) assertTrue("${v.text} is ${v.textSize}px", v.textSize >= 30f)
        }
    }

    @Test fun startIsDisabledWithoutAnAvailableUnblockedChosenCamera() {
        val cam = LinkFixtures.camera; val mic = LinkFixtures.mic
        fun startEnabled(st: LinkState): Boolean {
            val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, true, {}) {}; s.render(st, false)
            return all(s.root).filterIsInstance<Button>().first { it.text == "Start" }.isEnabled
        }
        val base = LinkFixtures.linked()
        assertFalse(startEnabled(base))
        assertFalse(startEnabled(base.copy(selected = setOf(mic))))
        assertFalse(startEnabled(base.copy(selected = setOf(mic), denied = setOf(cam))))
        assertFalse(startEnabled(base.copy(selected = setOf(cam), inventory = Inventory(base.inventory.screens, setOf(SourceKind.MICROPHONE)))))
        assertTrue(startEnabled(base.copy(selected = setOf(cam))))
        assertTrue(startEnabled(base.copy(selected = setOf(cam, mic))))
    }

    @Test @org.robolectric.annotation.Config(qualifiers = "w960dp-h540dp-land-television-xhdpi")
    fun tvDialogButtonsAndClearBlockMeetTypeAndPadding() {
        val st = LinkFixtures.linked().copy(denied = setOf(LinkFixtures.camera))
        val s = screen(FormFactor.TV); s.render(st, false)
        val clear = all(s.root).filterIsInstance<Button>().first { it.text.toString().startsWith("Clear") }
        assertTrue(clear.paddingLeft >= 32 && clear.paddingRight >= 32)
        clear.performClick()
        var d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        for (b in listOf(d.getButton(android.app.AlertDialog.BUTTON_NEGATIVE), d.getButton(android.app.AlertDialog.BUTTON_POSITIVE))) assertTrue("${b.text} ${b.textSize}px", b.textSize >= 30f)
        d.getButton(android.app.AlertDialog.BUTTON_NEGATIVE).performClick()
        val ok = LinkFixtures.linked().copy(selected = setOf(LinkFixtures.camera))
        val s2 = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.TV, true, {}) {}; s2.render(ok, false)
        all(s2.root).filterIsInstance<Button>().first { it.text == "Start" }.performClick()
        d = org.robolectric.shadows.ShadowAlertDialog.getLatestAlertDialog()
        for (b in listOf(d.getButton(android.app.AlertDialog.BUTTON_NEGATIVE), d.getButton(android.app.AlertDialog.BUTTON_POSITIVE))) assertTrue("${b.text} ${b.textSize}px", b.textSize >= 30f)
    }

    @Test fun receiveOnlyGrantShowsNoSensorControlsOrStart() {
        val g = Grant("ops@example.test", "Org", listOf(InstanceOffer("r1", "Receive A", setOf(Right.SCREEN))))
        val s = screen(FormFactor.TV); s.render(LinkState(grant = g, inventory = Inventory(listOf(LocalScreen("d0", "Built-in display", Availability.AVAILABLE)), setOf(SourceKind.CAMERA, SourceKind.MICROPHONE))), false)
        assertTrue(all(s.root).none { it is android.widget.Switch })
        assertTrue(all(s.root).filterIsInstance<Button>().none { it.text.toString().startsWith("Start") })
    }

    @Test fun tvTextMeetsTheMinimumResolvedSize() {
        val s = screen(FormFactor.TV); s.render(LinkFixtures.pending(), true)
        val d = RuntimeEnvironment.getApplication().resources.displayMetrics
        val tagged = all(s.root).filterIsInstance<TextView>().filter { it.tag is ReviewItem }
        assertTrue(tagged.isNotEmpty())
        // Review lines are at least 27 sp (18 sp x TV scale) in resolved pixels.
        for (v in tagged) assertTrue("${v.text} is ${v.textSize}px", v.textSize >= 27f * d.scaledDensity - 0.5f)
        assertTrue(all(s.root).filterIsInstance<Button>().all { it.textSize >= 30f * d.scaledDensity - 0.5f })
    }

}

private fun targetScroll(d: android.app.AlertDialog): android.widget.ScrollView {
    fun all(v: View): List<View> = listOf(v) + ((v as? ViewGroup)?.let { g -> (0 until g.childCount).flatMap { all(g.getChildAt(it)) } } ?: emptyList())
    return all(d.window!!.decorView).filterIsInstance<android.widget.ScrollView>().first { sv -> all(sv).any { it.tag == "target" } }
}
