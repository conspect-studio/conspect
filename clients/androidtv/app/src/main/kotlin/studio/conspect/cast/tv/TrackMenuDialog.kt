package studio.conspect.cast.tv

import android.app.Activity
import android.app.Dialog
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.ColorDrawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.StateListDrawable
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.Window
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView

/**
 * The TV track menu (#849): a native dialog of two labelled groups (Audio, Subtitles incl. Off) in a scroll area, a
 * focus ring distinct from the selected check mark, and a footer outside the scroll area that counts the rows still
 * below. Sizes are dp/sp so the enlarged-text setting grows rows and the list scrolls instead of clipping.
 */
class TrackMenuDialog(private val activity: Activity) {
    class Entry(val group: String, val row: TrackMenu.Row, val onPick: () -> Unit)

    private fun dp(v: Float) = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, v, activity.resources.displayMetrics)
    private fun dpi(v: Float) = dp(v).toInt()

    private fun text(s: String, sp: Float, color: Int, bold: Boolean = false) = TextView(activity).apply {
        this.text = s
        setTextSize(TypedValue.COMPLEX_UNIT_SP, sp)
        setTextColor(color)
        includeFontPadding = false
        if (bold) setTypeface(Typeface.DEFAULT_BOLD)
    }

    fun show(audio: List<Entry>, subtitles: List<Entry>): Dialog {
        val dialog = Dialog(activity)
        dialog.requestWindowFeature(Window.FEATURE_NO_TITLE)
        val metrics = activity.resources.displayMetrics
        val scale = activity.resources.configuration.fontScale.coerceAtLeast(1f)

        val root = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            background = GradientDrawable().apply { setColor(BG); cornerRadius = dp(14f) }
        }
        root.addView(text("Tracks", 26f, TEXT, bold = true).apply {
            setPadding(dpi(28f), dpi(18f), dpi(28f), dpi(14f))
        })
        root.addView(View(activity).apply { setBackgroundColor(LINE) }, LinearLayout.LayoutParams(-1, 1))

        val list = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dpi(8f), dpi(6f), dpi(8f), dpi(6f))
        }
        val rows = ArrayList<View>()
        var firstFocus: View? = null
        fun group(title: String, entries: List<Entry>) {
            if (entries.isEmpty()) return
            list.addView(text(title.uppercase(), 15f, MUTED, bold = true).apply {
                letterSpacing = 0.15f
                setPadding(dpi(20f), dpi(14f), dpi(20f), dpi(4f))
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                tag = HEADING
            })
            entries.forEach { e ->
                val row = row(e, dialog)
                rows += row
                list.addView(row)
                if (firstFocus == null && e.group == "Audio" && e.row.selected) firstFocus = row
            }
        }
        group("Audio", audio)
        group("Subtitles", subtitles)
        val bottomInset = dpi(14f)
        val scroll = PagedScrollView(activity, list, bottomInset).apply {
            id = R.id.track_menu_scroll
            isVerticalFadingEdgeEnabled = false
            isVerticalScrollBarEnabled = true
            scrollBarStyle = View.SCROLLBARS_INSIDE_OVERLAY
            addView(list)
        }
        root.addView(scroll, LinearLayout.LayoutParams(-1, 0, 1f))

        val footer = text("\u25BC 99 more below", 17f, MUTED, bold = true).apply {
            setPadding(dpi(28f), dpi(12f), dpi(28f), dpi(12f))
            visibility = View.GONE
            id = R.id.track_menu_footer
            maxLines = 1
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }
        val footerLine = View(activity).apply { setBackgroundColor(LINE); visibility = View.GONE }
        root.addView(footerLine, LinearLayout.LayoutParams(-1, 1))
        root.addView(footer, LinearLayout.LayoutParams(-1, ViewGroup.LayoutParams.WRAP_CONTENT))

        val width = (dp(520f) * scale).coerceAtMost(metrics.widthPixels * 0.8f).toInt()
        val cap = (metrics.heightPixels * 0.84f).toInt()
        // Size first, from the content with no footer: when everything fits there is no scrolling and no footer;
        // when it does not, the footer strip is allocated for good (it is only ever shown or hidden, never added
        // later, so the list's viewport never changes size under the focus and the footer is never squeezed out).
        root.measure(
            View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(0, View.MeasureSpec.UNSPECIFIED),
        )
        val overflow = root.measuredHeight > cap
        if (overflow) {
            footer.visibility = View.INVISIBLE
            footerLine.visibility = View.INVISIBLE
        }
        list.setPadding(dpi(8f), dpi(6f), dpi(8f), bottomInset)

        fun refreshFooter() {
            if (!overflow) return
            val hidden = TrackMenu.hiddenBelow(rows.map { it.bottom }, scroll.windowBottom())
            val message = TrackMenu.moreBelow(hidden)
            val state = if (message == null) View.INVISIBLE else View.VISIBLE
            if (message != null) footer.text = "\u25BC $message"
            footer.visibility = state
            footerLine.visibility = state
        }
        // The scroll view itself decides every scroll target from the current geometry (see PagedScrollView), so there
        // is nothing to race here: the footer only mirrors the position.
        scroll.viewTreeObserver.addOnScrollChangedListener { refreshFooter() }
        scroll.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> refreshFooter() }

        dialog.setContentView(root)
        dialog.window?.apply {
            setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
            setLayout(width, if (overflow) cap else (root.measuredHeight + dpi(8f)).coerceAtMost(cap))
        }
        dialog.show()
        (firstFocus ?: rows.firstOrNull())?.requestFocus()
        return dialog
    }

    private fun row(e: Entry, dialog: Dialog): View {
        val r = LinearLayout(activity).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            isFocusable = true
            isClickable = true
            setOnClickListener { e.onPick(); dialog.dismiss() }
            isFocusableInTouchMode = true
            minimumHeight = dpi(52f)
            setPadding(dpi(12f), dpi(6f), dpi(16f), dpi(6f))
            background = StateListDrawable().apply {
                addState(intArrayOf(android.R.attr.state_focused), GradientDrawable().apply {
                    setColor(FOCUS_BG); setStroke(dpi(3f), FOCUS_RING); cornerRadius = dp(10f)
                })
                addState(intArrayOf(), GradientDrawable().apply { setColor(Color.TRANSPARENT); cornerRadius = dp(10f) })
            }
            contentDescription = TrackMenu.describe(e.group, e.row)
        }
        val mark = text(if (e.row.selected) "\u2713" else "", 18f, BG, bold = true).apply {
            gravity = Gravity.CENTER
            background = GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                if (e.row.selected) setColor(TEXT) else { setColor(Color.TRANSPARENT); setStroke(dpi(2f), MUTED) }
            }
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }
        r.addView(mark, LinearLayout.LayoutParams(dpi(26f), dpi(26f)).apply { rightMargin = dpi(14f) })
        // The name takes the remaining width and wraps (two lines) or ellipsizes; the tag and "Selected" never shrink,
        // so a 64-character slot name cannot push them out of the row.
        val label = text(e.row.label, 22f, TEXT, bold = e.row.selected).apply {
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            maxLines = 2
            ellipsize = android.text.TextUtils.TruncateAt.END
            minWidth = dpi(80f)
        }
        r.addView(label, LinearLayout.LayoutParams(0, -2, 1f))
        e.row.code?.let {
            r.addView(text(it, 16f, MUTED).apply {
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                maxLines = 1
            }, LinearLayout.LayoutParams(-2, -2).apply { leftMargin = dpi(10f) })
        }
        if (e.row.selected) {
            r.addView(text("Selected", 18f, TEXT, bold = true).apply {
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                maxLines = 1
            }, LinearLayout.LayoutParams(-2, -2).apply { leftMargin = dpi(14f) })
        }
        r.layoutParams = LinearLayout.LayoutParams(-1, -2)
        return r
    }

    /**
     * A ScrollView whose every scroll target is a whole-row window computed from the current child geometry, whether it
     * comes from D-pad focus, a page key or an accessibility action. Nothing is stored between calls: a resize, a font
     * change or a new window size simply recomputes, and the end padding is re-derived on every layout.
     */
    private class PagedScrollView(
        ctx: Activity, private val list: LinearLayout, private val inset: Int,
    ) : ScrollView(ctx) {
        private fun spans(): List<TrackMenu.Span> = (0 until list.childCount).map { i ->
            val c = list.getChildAt(i)
            val heading = c.tag == HEADING
            val afterHeading = i > 0 && list.getChildAt(i - 1).tag == HEADING
            TrackMenu.Span(c.top, c.bottom, anchor = heading || !afterHeading)
        }

        protected override fun computeScrollDeltaToGetChildRectOnScreen(rect: android.graphics.Rect): Int =
            TrackMenu.scrollDelta(spans(), list.height, height, scrollY, rect.top, rect.bottom)

        fun windowBottom() = TrackMenu.visibleBottom(spans(), list.height, height, scrollY)

        init {
            // Every move is a synchronous scrollTo from current geometry. The framework's animated paths (e.g. the one
            // onSizeChanged starts before the new layout exists) would otherwise run on and overwrite a corrected position.
            isSmoothScrollingEnabled = false
        }

        private fun focusedRow(): View? {
            var row = findFocus()
            while (row != null && row.parent !== list) row = row.parent as? View
            return row
        }

        /** Focusable rows wholly inside the window starting at [y] (headings are not focusable). */
        private fun wholeRows(y: Int): List<View> {
            val bottom = TrackMenu.visibleBottom(spans(), list.height, height, y)
            return (0 until list.childCount).map { list.getChildAt(it) }
                .filter { it.isFocusable && it.top >= y && it.bottom <= bottom }
        }

        /**
         * One page move. The target page is computed first and must contain a whole focusable row: otherwise nothing
         * moves and the call reports failure. The previous focus is kept when it is on the new page, else the nearest
         * whole row to the direction of travel takes it, so CENTER can never activate a row that is not on screen.
         */
        private fun pageTo(forward: Boolean): Boolean {
            val max = TrackMenu.maxScroll(list.height, height)
            // Nothing further in this direction is hidden (every focusable row that way is already wholly shown): a
            // terminal page is a no-op that leaves scroll and focus alone, never a focus change that exposes nothing.
            val shownBottom = windowBottom()
            val hiddenThatWay = (0 until list.childCount).map { list.getChildAt(it) }.any {
                it.isFocusable && if (forward) it.bottom > shownBottom else it.top < scrollY
            }
            if (!hiddenThatWay) return false
            val first = TrackMenu.pageTarget(spans(), list.height, height, scrollY, forward)
            // The whole-row window first; when it holds no focusable row (a heading alone fits), keep searching in the
            // direction of travel at row starts, so a tiny viewport still crosses between groups. Only no-op at the end.
            val rowStarts = (0 until list.childCount).map { list.getChildAt(it) }.filter { it.isFocusable }
                .map { minOf(it.top, max) }.distinct()
                .filter { if (forward) it > scrollY else it < scrollY }
                .let { if (forward) it.sorted() else it.sortedDescending() }
            val target = (listOf(first) + rowStarts).firstOrNull {
                it != scrollY && (it > scrollY) == forward && wholeRows(it).isNotEmpty()
            } ?: return false
            val rows = wholeRows(target)
            val keep = focusedRow()?.takeIf { it in rows }
            scrollTo(0, target)
            clip()
            (keep ?: if (forward) rows.first() else rows.last()).requestFocus()
            return true
        }

        /** PAGE_UP/PAGE_DOWN are routed here explicitly: stock ScrollView only pages on them from API 34. */
        override fun dispatchKeyEvent(event: android.view.KeyEvent): Boolean {
            val forward = when (event.keyCode) {
                android.view.KeyEvent.KEYCODE_PAGE_DOWN -> true
                android.view.KeyEvent.KEYCODE_PAGE_UP -> false
                else -> return super.dispatchKeyEvent(event)
            }
            if (event.action == android.view.KeyEvent.ACTION_DOWN && event.repeatCount == 0) pageTo(forward)
            return true // consumed on every API level, so API 34+ cannot page a second time
        }

        // Every way of paging (directional and generic accessibility actions, page keys) takes the one whole-row path.
        override fun performAccessibilityAction(action: Int, arguments: android.os.Bundle?): Boolean {
            val forward = TrackMenu.pageForward(action) ?: return super.performAccessibilityAction(action, arguments)
            return isEnabled && pageTo(forward)
        }

        override fun pageScroll(direction: Int): Boolean = pageTo(direction == View.FOCUS_DOWN)

        /** D-pad Up/Down only move focus to the neighbouring row; the focus change then scrolls by whole rows. */
        override fun arrowScroll(direction: Int): Boolean {
            val current = findFocus()?.takeIf { it !== this && it.parent === list } ?: return false
            val next = android.view.FocusFinder.getInstance().findNextFocus(this, current, direction) ?: return false
            return next.requestFocus(direction)
        }

        override fun onScrollChanged(l: Int, t: Int, oldl: Int, oldt: Int) {
            super.onScrollChanged(l, t, oldl, oldt)
            clip()
        }

        /** Clip the viewport to whole rows so the slack under the last whole row never shows a fragment of the next. */
        private fun clip() {
            if (height == 0 || list.childCount == 0) return
            clipBounds = android.graphics.Rect(0, 0, width, windowBottom() - scrollY)
        }

        override fun onLayout(changed: Boolean, l: Int, t: Int, r: Int, b: Int) {
            super.onLayout(changed, l, t, r, b)
            clip()
            post { fitEnd() }
        }

        /** Re-derive the bottom padding from the current viewport so the last window starts on a whole row. */
        private fun fitEnd() {
            if (height == 0 || list.childCount == 0) return
            val base = list.getChildAt(list.childCount - 1).bottom + inset
            val want = inset + TrackMenu.endPadding(spans(), base, height)
            if (list.paddingBottom != want) { list.setPadding(list.paddingLeft, list.paddingTop, list.paddingRight, want); return }
            // Settled: keep the focused row wholly shown on a whole-row window (a resize clamp may have left a fragment).
            var row = findFocus()
            while (row != null && row.parent !== list) row = row.parent as? View
            val d = row?.let { TrackMenu.scrollDelta(spans(), list.height, height, scrollY, it.top, it.bottom) } ?: 0
            if (d != 0) scrollTo(0, scrollY + d)
            clip()
        }
    }

    private companion object {
        const val HEADING = "track-heading"
        val BG = Color.parseColor("#141a24")
        val LINE = Color.parseColor("#2a3342")
        val TEXT = Color.parseColor("#eef2f7")
        val MUTED = Color.parseColor("#a8b2c0")
        val FOCUS_BG = Color.parseColor("#23324d")
        val FOCUS_RING = Color.parseColor("#5b9bff")
    }
}
