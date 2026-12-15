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

    private fun group(scroll: ScrollView): String {
        var row = scroll.findFocus()
        while (row != null && row.parent !== list(scroll)) row = row.parent as? View
        return row!!.contentDescription.toString().substringBefore(":")
    }

    @Test fun tinyViewportCrossesAudioToSubtitlesAndBackWithEveryPageRoute() {
        val routes = listOf<Pair<String, (Dialog, ScrollView, Boolean) -> Unit>>(
            "page keys" to { d, _, fwd -> d.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN,
                if (fwd) KeyEvent.KEYCODE_PAGE_DOWN else KeyEvent.KEYCODE_PAGE_UP)); Unit },
            "generic actions" to { _, sc, fwd -> sc.performAccessibilityAction(if (fwd) AccessibilityNodeInfo.ACTION_SCROLL_FORWARD
                else AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD, null); Unit },
            "directional actions" to { _, sc, fwd -> sc.performAccessibilityAction(if (fwd) android.R.id.accessibilityActionScrollDown
                else android.R.id.accessibilityActionScrollUp, null); Unit },
        )
        for ((name, page) in routes) {
            picked.clear()
            val (dialog, scroll) = open()
            val list = list(scroll)
            resizeTo(scroll, list.getChildAt(1).height + list.getChildAt(0).height - 2) // heading and row never fit together
            assertEquals(name, "Audio", group(scroll))
            var crossed = false
            repeat(40) {
                if (crossed) return@repeat
                page(dialog, scroll, true); idle()
                assertSettled(scroll); focusedWhollyVisible(scroll)
                crossed = group(scroll) == "Subtitles"
            }
            assertTrue("$name crosses Audio to Subtitles going forward", crossed)
            dialog.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DPAD_CENTER))
            dialog.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_DPAD_CENTER))
            assertEquals("$name activates the visible focused row", 1, picked.size)
            assertTrue(picked[0].startsWith("Subtitles"))
            val (d2, s2) = open()
            resizeTo(s2, list(s2).getChildAt(1).height + list(s2).getChildAt(0).height - 2)
            repeat(60) { page(d2, s2, true); idle() } // to the end
            assertEquals("$name reaches the last group", "Subtitles", group(s2))
            var back = false
            repeat(60) {
                if (back) return@repeat
                page(d2, s2, false); idle()
                assertSettled(s2); focusedWhollyVisible(s2)
                back = group(s2) == "Audio"
            }
            assertTrue("$name crosses Subtitles to Audio going back", back)
        }
    }

    private fun pageBy(route: String, dialog: Dialog, scroll: ScrollView, fwd: Boolean) {
        when (route) {
            "keys" -> dialog.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, if (fwd) KeyEvent.KEYCODE_PAGE_DOWN else KeyEvent.KEYCODE_PAGE_UP))
            "generic" -> scroll.performAccessibilityAction(if (fwd) AccessibilityNodeInfo.ACTION_SCROLL_FORWARD else AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD, null)
            else -> scroll.performAccessibilityAction(if (fwd) android.R.id.accessibilityActionScrollDown else android.R.id.accessibilityActionScrollUp, null)
        }
        idle()
    }

    @Test fun terminalPagesAreNoOpsAndNeverMoveFocusWhenNothingIsHidden() {
        for (route in listOf("keys", "generic", "directional")) {
            val (dialog, scroll) = open()
            val list = list(scroll)
            // a viewport where, at the end, the last two subtitle rows are both wholly visible
            resizeTo(scroll, list.getChildAt(0).height + 2 * list.getChildAt(1).height + 4)
            repeat(40) { pageBy(route, dialog, scroll, true) }
            // focus the earlier of the last two rows, both wholly shown, then page on: nothing is hidden below
            val rows = (0 until list.childCount).map { list.getChildAt(it) }.filter { it.isFocusable }
            val shownBottom = scroll.scrollY + scroll.clipBounds!!.bottom
            val earlier = rows[rows.size - 2]
            assertTrue("both last rows shown", earlier.top >= scroll.scrollY && rows.last().bottom <= shownBottom)
            earlier.requestFocus(); idle()
            val y = scroll.scrollY
            repeat(3) {
                pageBy(route, dialog, scroll, true)
                assertEquals("$route no scroll", y, scroll.scrollY)
                assertTrue("$route focus unchanged", scroll.findFocus() === earlier)
            }
            // symmetric: at the top with every earlier row shown, a backward page changes nothing
            val (d2, s2) = open()
            val first = s2.findFocus()
            repeat(3) {
                pageBy(route, d2, s2, false)
                assertEquals(0, s2.scrollY)
                assertTrue("$route reverse focus unchanged", s2.findFocus() === first)
            }
        }
    }

    @Test fun terminalPageBelowMaxScrollWithBothLastRowsShownLeavesScrollAndFocusAlone() {
        for (route in listOf("keys", "generic", "directional")) {
            val (dialog, scroll) = open()
            val list = list(scroll)
            val rows = (0 until list.childCount).map { list.getChildAt(it) }.filter { it.isFocusable }
            val earlier = rows[rows.size - 2]; val last = rows.last()
            resizeTo(scroll, last.bottom - earlier.top + 2) // the last two rows fit with 2px to spare
            val max = TrackMenu.maxScroll(list.height, scroll.height)
            scroll.scrollTo(0, earlier.top) // staged: last two rows wholly shown, and short of the end of the range
            idle()
            assertTrue("staged below max: ${scroll.scrollY} < $max", scroll.scrollY < max)
            assertTrue(last.bottom <= scroll.scrollY + scroll.clipBounds!!.bottom && earlier.top >= scroll.scrollY)
            earlier.requestFocus(); idle()
            val y = scroll.scrollY
            repeat(3) {
                pageBy(route, dialog, scroll, true)
                assertEquals("$route scroll unchanged", y, scroll.scrollY)
                assertTrue("$route focus unchanged", scroll.findFocus() === earlier)
            }
        }
    }
}
