package studio.conspect.cast.tv.link

import android.content.Intent
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.ScrollView
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** A real, attached activity: evidence is lost on resize and restored only by the current viewport. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ShellActivityReviewTest {
    private fun all(v: View): List<View> =
        listOf(v) + ((v as? ViewGroup)?.let { g -> (0 until g.childCount).flatMap { all(g.getChildAt(it)) } } ?: emptyList())

    private fun layout(a: ShellActivity, w: Int, h: Int) {
        val root = a.findViewById<ViewGroup>(android.R.id.content).getChildAt(0)
        root.measure(View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY))
        root.layout(0, 0, w, h)
        root.viewTreeObserver.dispatchOnGlobalLayout()
    }

    private fun scroll(a: ShellActivity) = all(a.findViewById(android.R.id.content)).filterIsInstance<ScrollView>().first()
    private fun accept(a: ShellActivity) = all(a.findViewById(android.R.id.content)).filterIsInstance<Button>().first { it.text == "Accept" }

    private fun readThrough(a: ShellActivity) {
        val s = scroll(a); val total = s.getChildAt(0).height
        var y = 0
        while (y < total) { s.scrollTo(0, y); y += s.height / 2 }
        s.scrollTo(0, total)
    }

    @Test fun resizeWithdrawsEvidenceAndOnlyTheCurrentViewportRestoresIt() {
        RuntimeEnvironment.setFontScale(2f)
        val a = Robolectric.buildActivity(FixtureShellActivity::class.java, Intent().putExtra("scenario", "approval"))
            .setup().get()
        layout(a, 400, 300)
        val total = scroll(a).getChildAt(0).height
        assertTrue(total > scroll(a).height)
        assertFalse(accept(a).isEnabled)
        readThrough(a)
        assertTrue("fully read in the first viewport", accept(a).isEnabled)

        layout(a, 400, 260) // real resize: all earlier credit no longer maps to what is on screen
        assertFalse("evidence lost on resize", accept(a).isEnabled)
        scroll(a).scrollTo(0, scroll(a).getChildAt(0).height) // jumping to the end proves nothing
        assertFalse(accept(a).isEnabled)
        readThrough(a)
        assertTrue("restored by the current viewport", accept(a).isEnabled)
    }

    @Test fun aReplacedViewportCanNeverCreditTheNewOne() {
        RuntimeEnvironment.setFontScale(2f)
        val events = mutableListOf<LinkEvent>()
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.PHONE, false, {}) { events += it }
        val st = LinkFixtures.pending()
        s.render(st, true)
        val old = scrollOf(s.root)
        old.layout(0, 0, 400, 300)
        s.render(st, true) // new offer/screen replaces the viewport
        events.clear()
        val total = old.getChildAt(0).height
        var y = 0
        while (y < total + 300) { old.scrollTo(0, y); old.viewTreeObserver.takeIf { it.isAlive }?.dispatchOnGlobalLayout(); y += 100 }
        assertTrue("detached viewport emitted nothing: $events", events.isEmpty())
        s.detach()
        assertEquals(0, events.size)
    }

    private fun insets(a: ShellActivity, l: Int, tp: Int, r: Int, b: Int) {
        val root = a.findViewById<ViewGroup>(android.R.id.content).getChildAt(0)
        root.dispatchApplyWindowInsets(android.view.WindowInsets.Builder()
            .setInsets(android.view.WindowInsets.Type.systemBars(), android.graphics.Insets.of(l, tp, r, b)).build())
        layout(a, root.width, root.height)
    }

    private fun launch() = Robolectric.buildActivity(FixtureShellActivity::class.java, Intent().putExtra("scenario", "approval")).setup().get()

    @Test fun multiScreenReadKeepsAcceptEnabledAndTheFooterSlotNeverMoves() {
        RuntimeEnvironment.setFontScale(2f)
        val a = launch(); layout(a, 400, 420)
        fun label(s: String) = all(a.findViewById(android.R.id.content)).filterIsInstance<android.widget.TextView>().first { it.text.toString().contains(s) }
        val before = scroll(a).height
        assertEquals(View.VISIBLE, label("Accept turns on once").visibility)
        assertEquals(View.INVISIBLE, label("Accept is ready").visibility)
        readThrough(a); layout(a, 400, 420) // enabling must not resize the viewport
        assertTrue(accept(a).isEnabled)
        assertEquals(View.INVISIBLE, label("Accept turns on once").visibility)
        assertEquals(View.VISIBLE, label("Accept is ready").visibility)
        assertEquals("footer slot is reserved: viewport unchanged", before, scroll(a).height)
        assertTrue("credit survives the enable", accept(a).isEnabled)
    }

    @Test fun insetOnlyChangeDropsCreditAndTerminalJumpDoesNotRestore() {
        RuntimeEnvironment.setFontScale(2f)
        val a = launch(); layout(a, 400, 420)
        readThrough(a); assertTrue(accept(a).isEnabled)
        insets(a, 0, 60, 0, 90) // same window size, new effective viewport
        assertFalse("inset-only change withdraws credit", accept(a).isEnabled)
        scroll(a).scrollTo(0, scroll(a).getChildAt(0).height)
        assertFalse("terminal jump restores nothing", accept(a).isEnabled)
        readThrough(a)
        assertTrue(accept(a).isEnabled)
    }

    private fun tvScreen(events: MutableList<LinkEvent>): ShellScreen {
        RuntimeEnvironment.setFontScale(2f)
        val s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.TV, false, {}) { events += it }
        s.render(LinkFixtures.pending(), true); return s
    }

    private fun layoutScreen(s: ShellScreen, w: Int, h: Int) {
        s.root.measure(View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY))
        s.root.layout(0, 0, w, h); (scrollOf(s.root)).viewTreeObserver.dispatchOnGlobalLayout()
    }

    /** The old lossy signature (L*31 + T*17 + B*7), kept here only to prove the chosen case really collides under it. */
    private fun legacy(l: Int, tp: Int, b: Int) = l * 31 + tp * 17 + b * 7

    @Test fun sameSizeInsetCollisionStillWithdrawsCredit() {
        // L/T/R/B (0,31,10,0) -> (10,0,0,31): legacy value is 527 for both and effective width/height are equal.
        assertEquals(527, legacy(0, 31, 0)); assertEquals(527, legacy(10, 0, 31))
        assertEquals(800 - 10, 800 - 0 - 10); assertEquals(400 - 31, 400 - 0 - 31) // both: 790 x 369 -> dimensions equal
        assertEquals(legacy(0, 31, 0), legacy(10, 0, 31)) // old code would have seen "no change" and kept the credit
        val ev = mutableListOf<LinkEvent>()
        val s = tvScreen(ev); layoutScreen(s, 800, 400)
        val sv = scrollOf(s.root)
        sv.setPadding(0, 31, 10, 0); layoutScreen(s, 800, 400)
        ev.clear()
        sv.setPadding(10, 0, 0, 31)
        layoutScreen(s, 800, 400)
        assertTrue("exact-field geometry sees the change", ev.any { it is LinkEvent.ReviewReset })
    }

    private fun offsetIn(v: View, ancestor: View): Int {
        var y = 0; var p = v
        while (p !== ancestor) { y += p.top; p = p.parent as View }
        return y
    }

    @Test fun rowCrossingTheUnsafeTvStripIsNotCreditedButASafeRowIs() {
        val ev = mutableListOf<LinkEvent>()
        val s = tvScreen(ev)
        s.applyInsets(android.view.WindowInsets.Builder().setInsets(android.view.WindowInsets.Type.systemBars(), android.graphics.Insets.of(0, 0, 0, 80)).build())
        layoutScreen(s, 1280, 360)
        val sv = scrollOf(s.root)
        val body = sv.getChildAt(0) as ViewGroup
        val safeH = sv.height - sv.paddingBottom
        val rows = all(body).filter { it.tag is ReviewItem && it.height > 0 }
        val target = rows.last()
        val key = target.tag as ReviewItem
        val top = offsetIn(target, body); val bottom = top + target.height
        fun revealed() = ev.filterIsInstance<LinkEvent.ItemsRevealed>().flatMap { it.items }.toSet()

        // Place the row so its bottom sits 40 px inside the clipped strip (visible only to the unsafe area).
        ev.clear(); (sv.viewTreeObserver).dispatchOnGlobalLayout()
        sv.scrollTo(0, (bottom + 40 - sv.height).coerceAtLeast(0))
        assertFalse("row crossing the unsafe strip is not credited", key in revealed())
        assertTrue("no Accept event is possible from it", ev.none { it is LinkEvent.Accept })

        // A row wholly inside the safe area is credited: put the same row exactly inside it.
        sv.scrollTo(0, (bottom - safeH).coerceAtLeast(0))
        if (target.height <= safeH) assertTrue("row wholly in the safe area is credited", key in revealed())
        // Accept only comes from the reducer's canAccept after every row; one cut row keeps it off.
        var st = LinkFixtures.pending()
        st = LinkMachine.reduce(st, LinkEvent.ItemsRevealed(revealed() - key)).state
        assertFalse(st.canAccept)
    }

    @Test fun tvPinnedActionsCarryTheBottomInsetAndStayBelowTheScroller() {
        val ev = mutableListOf<LinkEvent>()
        val s = tvScreen(ev)
        s.applyInsets(android.view.WindowInsets.Builder().setInsets(android.view.WindowInsets.Type.systemBars(), android.graphics.Insets.of(0, 0, 0, 80)).build())
        layoutScreen(s, 1280, 600)
        val sv = scrollOf(s.root); val bar = s.root.getChildAt(s.root.childCount - 1)
        assertTrue("actions carry the resolved bottom inset", bar.paddingBottom >= 80)
        assertTrue("scroller ends where the bar starts: no row sits under the footer", sv.bottom <= bar.top)
        assertTrue("bar stays inside the screen", bar.bottom <= 600)
    }

    @Test fun acceptStaysOffUntilTheDisclosureNoteItselfIsCovered() {
        RuntimeEnvironment.setFontScale(2f)
        val a = launch(); layout(a, 400, 420)
        val s = scroll(a); val body = s.getChildAt(0) as ViewGroup
        val note = all(body).first { (it.tag as? ReviewItem)?.kind == ReviewKind.DISCLOSURE }
        fun noteTop(): Int { var y = 0; var p: View = note; while (p !== body) { y += p.top; p = p.parent as View }; return y }
        // Read everything above the note in steps, stopping while the note is still (mostly) below the fold.
        var y = 0; val stop = noteTop() - s.height
        while (y < stop) { s.scrollTo(0, y); y += s.height / 2 }
        s.scrollTo(0, stop.coerceAtLeast(0))
        assertFalse("identity and rights alone do not enable Accept", accept(a).isEnabled)
        var z = stop.coerceAtLeast(0)
        while (z <= s.getChildAt(0).height) { s.scrollTo(0, z); z += s.height / 4 }
        assertTrue("enabled once the note was actually covered", accept(a).isEnabled)
    }

    @Test @org.robolectric.annotation.Config(qualifiers = "w960dp-h540dp-land-television-xhdpi")
    fun tvAtDoubleFontKeepsAUsableViewportAndCanStillBeReadThrough() {
        RuntimeEnvironment.setFontScale(2f)
        var st = LinkFixtures.pending()
        lateinit var s: ShellScreen
        s = ShellScreen(RuntimeEnvironment.getApplication(), FormFactor.TV, false, {}) {
            st = LinkMachine.reduce(st, it).state; s.updateAccept(st.canAccept)
        }
        s.render(st, true); s.applyInsets(android.view.WindowInsets.Builder().build())
        layoutScreen(s, 1920, 1080)
        val sv = scrollOf(s.root)
        println("TV200 viewport=${sv.height}")
        assertTrue("viewport ${sv.height}px is at least a quarter of the screen", sv.height >= 270)
        var y = 0
        while (y <= sv.getChildAt(0).height) { sv.scrollTo(0, y); y += sv.height / 2 }
        sv.scrollTo(0, sv.getChildAt(0).height)
        assertTrue(st.canAccept)
    }
}
