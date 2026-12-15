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
        val old = s.root.getChildAt(0) as ScrollView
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
}
