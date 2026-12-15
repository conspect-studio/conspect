package studio.conspect.cast.tv

import android.app.Activity
import android.app.Dialog
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.LinearLayout
import android.widget.ScrollView
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

/** The real dialog on the real framework ScrollView: visible focus, activation and framework ordering (#849). */
@RunWith(RobolectricTestRunner::class)
@Config(qualifiers = "w640dp-h400dp-mdpi", sdk = [33]) // API 33: stock ScrollView does not dispatch PAGE_UP/DOWN to pageScroll
class TrackMenuDialogTest {
    private val picked = ArrayList<String>()

    private fun open(): Pair<Dialog, ScrollView> {
        val activity = Robolectric.buildActivity(Activity::class.java).setup().get()
        fun e(g: String, i: Int, sel: Boolean) = TrackMenuDialog.Entry(g, TrackMenu.Row("$g $i", null, sel)) { picked += "$g $i" }
        val dialog = TrackMenuDialog(activity).show(
            (0 until 2).map { e("Audio", it, it == 0) }, (0 until 9).map { e("Subtitles", it, false) },
        )
        shadowOf(android.os.Looper.getMainLooper()).idle()
        val scroll = dialog.findViewById<ScrollView>(R.id.track_menu_scroll)
        assertNotNull(scroll)
        return dialog to scroll
    }

    private fun list(scroll: ScrollView) = scroll.getChildAt(0) as LinearLayout
    private fun idle() = shadowOf(android.os.Looper.getMainLooper()).idle()

    private fun assertSettled(scroll: ScrollView) {
        val list = list(scroll)
        val bottom = scroll.scrollY + scroll.height
        for (i in 0 until list.childCount) {
            val c = list.getChildAt(i)
            assertTrue("top fragment at y=${scroll.scrollY}", !(c.top < scroll.scrollY && c.bottom > scroll.scrollY))
        }
        val clip = scroll.clipBounds
        assertNotNull(clip)
        val shownBottom = scroll.scrollY + clip!!.bottom
        for (i in 0 until list.childCount) {
            val c = list.getChildAt(i)
            assertTrue("bottom fragment at ${scroll.scrollY}", !(c.top < shownBottom && c.bottom > shownBottom))
        }
        assertTrue(shownBottom <= bottom)
    }

    private fun focusedWhollyVisible(scroll: ScrollView): View {
        var row = scroll.findFocus()
        while (row != null && row.parent !== list(scroll)) row = row.parent as? View
        assertNotNull("a row holds focus", row)
        val shownBottom = scroll.scrollY + scroll.clipBounds!!.bottom
        assertTrue("focused row ${row!!.top}-${row.bottom} wholly in $shownBottom from ${scroll.scrollY}",
            row.top >= scroll.scrollY && row.bottom <= shownBottom)
        return row
    }

    @Test fun pageKeysAndAccessibilityActionsMoveFocusToAVisibleRowAndCenterActivatesIt() {
        for (route in listOf("PAGE_DOWN", "ACTION_SCROLL_FORWARD", "ACTION_SCROLL_DOWN")) {
            picked.clear()
            val (dialog, scroll) = open()
            assertEquals(0, scroll.scrollY)
            when (route) {
                "PAGE_DOWN" -> dialog.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_PAGE_DOWN))
                "ACTION_SCROLL_FORWARD" -> scroll.performAccessibilityAction(AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, null)
                else -> scroll.performAccessibilityAction(android.R.id.accessibilityActionScrollDown, null)
            }
            idle()
            assertTrue("$route scrolled", scroll.scrollY > 0)
            assertSettled(scroll)
            val row = focusedWhollyVisible(scroll)
            dialog.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DPAD_CENTER))
            dialog.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_DPAD_CENTER))
            assertEquals("$route CENTER activates the visible focused row", 1, picked.size)
            assertEquals(row.contentDescription.toString().substringAfter(": ").substringBefore(","), picked[0])
        }
    }

    @Test fun pageUpReturnsFocusToAVisibleRow() {
        val (dialog, scroll) = open()
        scroll.performAccessibilityAction(AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, null)
        idle()
        dialog.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_PAGE_UP))
        idle()
        assertEquals(0, scroll.scrollY)
        assertSettled(scroll)
        focusedWhollyVisible(scroll)
    }

    @Test fun dpadDownWalkKeepsOneVisibleFocusedRowAtEveryStep() {
        val (dialog, scroll) = open()
        repeat(12) {
            dialog.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DPAD_DOWN))
            idle()
            assertSettled(scroll)
            focusedWhollyVisible(scroll)
        }
    }

    @Test fun resizeDoesNotLetTheFrameworkAnimationOverrideTheCorrectedPosition() {
        val (_, scroll) = open()
        repeat(12) { scroll.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DPAD_DOWN)); idle() }
        for (h in listOf(scroll.height - 10, scroll.height + 7, scroll.height - 33)) {
            val lp = scroll.layoutParams as LinearLayout.LayoutParams
            lp.weight = 0f; lp.height = h
            scroll.layoutParams = lp
            (scroll.parent as ViewGroup).requestLayout()
            scroll.measure(View.MeasureSpec.makeMeasureSpec(scroll.width, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY))
            scroll.layout(scroll.left, scroll.top, scroll.right, scroll.top + h)
            idle()
            val y = scroll.scrollY
            org.robolectric.shadows.ShadowSystemClock.advanceBy(java.time.Duration.ofSeconds(1))
            idle()
            assertEquals("no animation drift after settling", y, scroll.scrollY)
            assertSettled(scroll)
            focusedWhollyVisible(scroll)
        }
    }

    private fun resizeTo(scroll: ScrollView, h: Int) {
        val lp = scroll.layoutParams as LinearLayout.LayoutParams
        lp.weight = 0f; lp.height = h
        scroll.layoutParams = lp
        scroll.measure(View.MeasureSpec.makeMeasureSpec(scroll.width, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY))
        scroll.layout(scroll.left, scroll.top, scroll.right, scroll.top + h)
        idle()
    }

    @Test fun tinyViewportWhereHeadingAndRowFitSeparatelyNeverMovesToAHeadingOnlyPage() {
        val (dialog, scroll) = open()
        val list = list(scroll)
        val heading = list.getChildAt(0)
        val row = list.getChildAt(1)
        resizeTo(scroll, row.height + heading.height - 2) // each fits, the two together do not
        repeat(30) {
            val y = scroll.scrollY
            val before = scroll.findFocus()
            val handled = dialog.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_PAGE_DOWN))
            idle()
            assertTrue(handled)
            assertSettled(scroll)
            if (scroll.scrollY == y) assertTrue("no motion keeps the previous focus", scroll.findFocus() === before)
            focusedWhollyVisible(scroll)
        }
        repeat(30) {
            dialog.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_PAGE_UP)); idle()
            assertSettled(scroll)
            focusedWhollyVisible(scroll)
        }
        assertEquals(false, scroll.performAccessibilityAction(AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD, null) && scroll.scrollY > 0)
    }

    @Test fun otherAccessibilityActionsStillReachTheFrameworkDelegation() {
        val (_, scroll) = open()
        // not a page action: not consumed by the paging path, so the framework's own handling decides (and does not page)
        val y = scroll.scrollY
        scroll.performAccessibilityAction(AccessibilityNodeInfo.ACTION_FOCUS, null)
        assertEquals(y, scroll.scrollY)
    }
}
