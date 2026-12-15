package studio.conspect.cast.tv.link

import android.content.Context
import android.app.AlertDialog
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.StateListDrawable
import android.os.SystemClock
import android.util.TypedValue
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import studio.conspect.cast.tv.R

enum class FormFactor { PHONE, TABLET, TV }

/**
 * The client shell for all three form factors, built from a [LinkState]. It only draws state and emits
 * [LinkEvent]s; it never reads a sensor, a network or storage. Text is `sp`, wraps, and the actions are pinned
 * below a scrolling body so they never clip at large font scales.
 */
class ShellScreen(
    private val context: Context,
    private val form: FormFactor,
    private val captureAvailable: Boolean,
    private val onReview: () -> Unit,
    private val sink: (LinkEvent) -> Unit,
) {
    val root = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL; setBackgroundColor(BG) }
    private var accept: Button? = null
    private val guard = PressGuard(PressGuard.ACCEPT_HOLD_MS)
    private var scrollView: ScrollView? = null
    private var rejectButton: Button? = null
    private val tv get() = form == FormFactor.TV
    private val pad get() = if (tv) dp(48) else dp(20)
    private fun dp(v: Int) = (v * context.resources.displayMetrics.density).toInt()
    private fun sp(v: Float) = if (tv) v * 1.5f else v

    /** [reviewing] shows the exact-rights approval; otherwise a pending link shows a card that opens it. */
    fun render(s: LinkState, reviewing: Boolean) {
        detach()
        root.removeAllViews(); accept = null; rejectButton = null; scrollView = null
        val scroll = ScrollView(context).apply { isFillViewport = true; isVerticalScrollBarEnabled = true }
        scrollView = scroll
        val body = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL; setPadding(pad, pad, pad, pad) }
        val bar = LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL; gravity = Gravity.END
            setPadding(pad, dp(8), pad, dp(12)); setBackgroundColor(BAR)
        }
        when {
            s.phase == Phase.PENDING && reviewing -> approval(s, body, bar)
            s.phase == Phase.PENDING -> pendingCard(s, body, bar)
            s.phase == Phase.LINKED -> linked(s, body, bar)
            else -> unlinked(body)
        }
        scroll.addView(body)
        root.addView(scroll, LinearLayout.LayoutParams(-1, 0, 1f))
        if (bar.childCount > 0) root.addView(bar, LinearLayout.LayoutParams(-1, -2))
        if (s.phase == Phase.PENDING && reviewing) trackReading(scroll, body, s)
    }

    /** Enables or disables Accept in place so revealing a row never rebuilds the scroll position. */
    fun updateAccept(enabled: Boolean) { accept?.isEnabled = enabled }

    private fun unlinked(body: LinearLayout) {
        title(body, R.string.shell_unlinked_title)
        text(body, R.string.shell_unlinked_body)
        status(body, R.string.shell_unconfigured)
    }

    private fun pendingCard(s: LinkState, body: LinearLayout, bar: LinearLayout) {
        title(body, R.string.shell_pending_title)
        text(body, R.string.shell_pending_body)
        status(body, R.string.shell_pending_status)
        bar.addView(button(context.getString(R.string.shell_review)) { onReview() })
    }

    private fun approval(s: LinkState, body: LinearLayout, bar: LinearLayout) {
        val o = s.offer!!
        title(body, R.string.shell_approve_title)
        if (s.grant != null) text(body, R.string.shell_approve_adds)
        text(body, R.string.shell_approve_lead)
        row(body, ReviewItem(ReviewKind.ACCOUNT, ""), context.getString(R.string.shell_row_account, cleanText(o.account)))
        row(body, ReviewItem(ReviewKind.ORG, ""), context.getString(R.string.shell_row_org, cleanText(o.org)))
        for (i in o.instances) {
            row(body, ReviewItem(ReviewKind.INSTANCE, i.id), context.getString(R.string.shell_instance_id, i.label, i.id), bold = true)
            for (r in Right.values()) if (r in i.rights) {
                row(body, ReviewItem(ReviewKind.RIGHT, "${i.id}/${r.name}"), "\u2022 " + context.getString(rightLabel(r)))
            }
        }
        text(body, R.string.shell_approve_default_off)
        val reject = button(context.getString(R.string.shell_reject)) { sink(LinkEvent.Reject) }
        rejectButton = reject
        val acc = button(context.getString(R.string.shell_accept)) { if (!tv) sink(LinkEvent.Accept) }
        acc.isEnabled = s.canAccept
        accept = acc
        if (tv) tvKeys(body, reject, acc)
        bar.addView(reject); bar.addView(acc)
    }

    /**
     * TV approval keys (TvNav table). Review is the scrolling body; every D-pad key is consumed, so the platform never
     * searches for a neighbour (and so never lands on Accept). Accept fires only through [PressGuard].
     */
    private fun tvKeys(body: LinearLayout, reject: Button, acc: Button) {
        val scroll = scrollView!!
        scroll.isFocusable = true; scroll.isFocusableInTouchMode = false
        fun view(f: TvFocus): View = when (f) { TvFocus.REVIEW -> scroll; TvFocus.REJECT -> reject; TvFocus.ACCEPT -> acc }
        fun nav(from: TvFocus): View.OnKeyListener = View.OnKeyListener { _, code, e ->
            val d = when (code) {
                KeyEvent.KEYCODE_DPAD_UP -> Dpad.UP; KeyEvent.KEYCODE_DPAD_DOWN -> Dpad.DOWN
                KeyEvent.KEYCODE_DPAD_LEFT -> Dpad.LEFT; KeyEvent.KEYCODE_DPAD_RIGHT -> Dpad.RIGHT
                else -> null
            }
            if (d != null) {
                if (e.action == KeyEvent.ACTION_DOWN && e.repeatCount == 0) {
                    // Down on Review reads further first, so every row can be revealed before leaving.
                    val more = from == TvFocus.REVIEW && d == Dpad.DOWN && scroll.canScrollVertically(1)
                    if (more) scroll.smoothScrollBy(0, scroll.height / 2)
                    else { val to = TvNav.move(from, d, acc.isEnabled); if (to != from) view(to).requestFocus() }
                }
                return@OnKeyListener true
            }
            if (from == TvFocus.ACCEPT && (code == KeyEvent.KEYCODE_DPAD_CENTER || code == KeyEvent.KEYCODE_ENTER)) {
                if (e.action == KeyEvent.ACTION_DOWN) guard.onKeyDown(SystemClock.uptimeMillis(), e.repeatCount > 0, e.deviceId, code)
                else if (e.action == KeyEvent.ACTION_UP) {
                    // A cancelled up never completes a press.
                    if (e.isCanceled) guard.cancel()
                    else if (guard.onKeyUp(e.deviceId, code) && acc.isEnabled) sink(LinkEvent.Accept)
                }
                return@OnKeyListener true
            }
            // Any other key on Accept (space, A, numpad enter...) is swallowed: it must not click.
            from == TvFocus.ACCEPT && code != KeyEvent.KEYCODE_BACK
        }
        scroll.setOnKeyListener(nav(TvFocus.REVIEW)); reject.setOnKeyListener(nav(TvFocus.REJECT)); acc.setOnKeyListener(nav(TvFocus.ACCEPT))
        acc.setOnFocusChangeListener { _, has -> if (has) guard.onFocus(SystemClock.uptimeMillis()) else guard.onFocusLost() }
        scroll.requestFocus()
    }

    private fun linked(s: LinkState, body: LinearLayout, bar: LinearLayout) {
        val g = s.grant!!
        val left = column(); val right = column()
        title(left, R.string.shell_linked_title)
        text(left, context.getString(R.string.shell_linked_org, cleanText(g.org), cleanText(g.account)))
        for (i in g.instances) {
            row(left, null, cleanText(i.label), bold = true)
            text(left, i.rights.joinToString(", ") { context.getString(rightLabel(it)) })
        }
        heading(right, R.string.shell_screens)
        if (s.inventory.screens.isEmpty()) text(right, R.string.shell_no_screens)
        for (d in s.inventory.screens) {
            val state = if (d.availability == Availability.AVAILABLE) R.string.shell_screen_available else R.string.shell_screen_unavailable
            text(right, cleanText(d.label) + " \u00B7 " + context.getString(state))
        }
        heading(right, R.string.shell_sources)
        val sharable = g.instances.filter { i -> i.rights.any { it != Right.SCREEN } }
        if (sharable.isEmpty()) text(right, R.string.shell_no_sources)
        for (i in sharable) {
            text(right, context.getString(R.string.shell_destination, i.label, i.id))
            for (k in SourceKind.values()) if (k.right in i.rights) {
                val key = SourceKey(i.id, k)
                val sw = Switch(context).apply {
                    setText(if (k == SourceKind.CAMERA) R.string.shell_camera else R.string.shell_microphone)
                    setTextColor(FG); setTextSize(TypedValue.COMPLEX_UNIT_SP, sp(18f))
                    isChecked = key in s.selected
                    isEnabled = k in s.inventory.sources && key !in s.denied && s.active == null
                    background = focusRing()
                    setOnCheckedChangeListener { _, on -> if (on != (key in s.selected)) sink(LinkEvent.Select(key, on)) }
                }
                right.addView(sw, LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(8) })
                if (k !in s.inventory.sources) text(right, R.string.shell_source_unavailable)
                if (key in s.denied) {
                    text(right, R.string.shell_denied)
                    right.addView(button(context.getString(R.string.shell_clear_denial)) {
                        confirm(R.string.shell_clear_title, context.getString(R.string.shell_clear_body, cleanText(i.label), context.getString(if (k == SourceKind.CAMERA) R.string.shell_camera else R.string.shell_microphone)), R.string.shell_clear_denial) { sink(LinkEvent.ClearDenial(key)) }
                    })
                }
            }
        }
        if (form == FormFactor.TABLET || tv) {
            body.addView(LinearLayout(context).apply {
                orientation = LinearLayout.HORIZONTAL
                addView(left, LinearLayout.LayoutParams(0, -2, 1f).apply { marginEnd = pad })
                addView(right, LinearLayout.LayoutParams(0, -2, 1f))
            })
        } else { body.addView(left); body.addView(right) }
        val a = s.active
        if (a != null) {
            val dest = g.instances.firstOrNull { it.id == a.instanceId }?.let { "${it.label} (${it.id})" } ?: a.instanceId
            val what = a.sources.joinToString(" + ") { context.getString(if (it == SourceKind.CAMERA) R.string.shell_camera else R.string.shell_microphone) }
            right.addView(tv(context.getString(R.string.shell_sharing, what, dest), 20f, ACCENT, true).apply { setPadding(0, dp(16), 0, 0) })
            bar.addView(button(context.getString(R.string.shell_stop)) { sink(LinkEvent.Stop(StopReason.LOCAL_STOP)) })
        } else {
            val dest = g.instances.firstOrNull { it.id == s.destination }
            val start = button(
                if (dest != null) context.getString(R.string.shell_start_to, dest.label, dest.id) else context.getString(R.string.shell_start),
            ) { dest?.let { sink(LinkEvent.Start(it.id, true)) } }
            start.isEnabled = captureAvailable && dest != null
            if (!captureAvailable) text(right, R.string.shell_capture_unavailable)
            bar.addView(button(context.getString(R.string.shell_forget)) {
                confirm(R.string.shell_forget_title, context.getString(R.string.shell_forget_body), R.string.shell_forget_confirm) { sink(LinkEvent.Forget) }
            })
            bar.addView(start)
        }
    }

    /** Destructive confirmation. Cancel is first and focused; the action needs a second, deliberate choice. */
    private fun confirm(title: Int, body: String, action: Int, run: () -> Unit) {
        val d = AlertDialog.Builder(context).setTitle(title).setMessage(body)
            .setNegativeButton(R.string.shell_cancel, null)
            .setPositiveButton(action) { _, _ -> run() }.create()
        d.show()
        d.getButton(AlertDialog.BUTTON_NEGATIVE)?.requestFocus()
    }

    private val coverage = Coverage()
    private var lastSize = 0 to 0

    /** Bumped by every [render] and [detach]. A tracker callback from an older generation does nothing at all. */
    private var generation = 0
    private var detachTracker: (() -> Unit)? = null

    /** Unregisters the review tracker and invalidates every callback it handed out. Safe to call repeatedly. */
    fun detach() {
        generation++
        detachTracker?.invoke(); detachTracker = null
    }

    /**
     * A row counts only when its whole height was seen across the observed viewport spans (tall rows need several
     * scroll positions). Evidence resets, and earlier reading is withdrawn, whenever the layout size changes.
     */
    private fun trackReading(scroll: ScrollView, body: LinearLayout, s: LinkState) {
        coverage.reset(); lastSize = 0 to 0
        val reported = HashSet<ReviewItem>(s.reviewed)
        val mine = generation
        var baselined = false
        fun check() {
            if (mine != generation || scroll !== scrollView) return // stale renderer: never credit a newer screen
            val size = scroll.width to scroll.height
            if (lastSize != size) {
                lastSize = size
                if (size.first != 0 || size.second != 0) {
                    // First sizing is the baseline; a later change withdraws earlier evidence and credit.
                    if (baselined) { coverage.reset(); reported.clear(); sink(LinkEvent.ReviewReset) }
                    baselined = true
                }
                if (mine != generation) return
            }
            val top = scroll.scrollY; val bottom = top + scroll.height
            val fresh = HashSet<ReviewItem>()
            for (n in 0 until body.childCount) {
                val v = body.getChildAt(n); val k = v.tag as? ReviewItem ?: continue
                coverage.observe(k, v.height, top - v.top, bottom - v.top)
                if (coverage.isRead(k) && reported.add(k)) fresh += k
            }
            if (fresh.isNotEmpty()) sink(LinkEvent.ItemsRevealed(fresh))
        }
        scroll.setOnScrollChangeListener { _, _, _, _, _ -> check() }
        val layout = android.view.ViewTreeObserver.OnGlobalLayoutListener { check() }
        scroll.viewTreeObserver.addOnGlobalLayoutListener(layout)
        detachTracker = {
            scroll.setOnScrollChangeListener(null)
            val vto = scroll.viewTreeObserver
            if (vto.isAlive) vto.removeOnGlobalLayoutListener(layout)
        }
    }

    private fun rightLabel(r: Right) = when (r) {
        Right.SCREEN -> R.string.shell_right_screen
        Right.CAMERA -> R.string.shell_right_camera
        Right.MICROPHONE -> R.string.shell_right_mic
    }

    private fun column() = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL }

    private fun title(p: LinearLayout, id: Int) = p.addView(tv(context.getString(id), 28f, FG, true))
    private fun heading(p: LinearLayout, id: Int) = p.addView(tv(context.getString(id), 20f, ACCENT, true).apply { setPadding(0, dp(16), 0, dp(4)) })
    private fun text(p: LinearLayout, id: Int) = text(p, context.getString(id))
    private fun text(p: LinearLayout, s: String) = p.addView(tv(s, 18f, MUTED, false).apply { setPadding(0, dp(6), 0, dp(2)) })
    private fun status(p: LinearLayout, id: Int) = p.addView(tv(context.getString(id), 16f, ACCENT, true).apply { setPadding(0, dp(16), 0, 0) })

    private fun row(p: LinearLayout, key: ReviewItem?, s: String, bold: Boolean = false) {
        val v = tv(s, 18f, FG, bold).apply { setPadding(0, dp(8), 0, dp(8)); tag = key }
        p.addView(v)
    }

    private fun tv(s: String, size: Float, color: Int, bold: Boolean) = TextView(context).apply {
        text = s; setTextColor(color); setTextSize(TypedValue.COMPLEX_UNIT_SP, sp(size))
        if (bold) setTypeface(typeface, Typeface.BOLD)
        ellipsize = null; maxLines = Int.MAX_VALUE
        textDirection = View.TEXT_DIRECTION_LOCALE
    }

    private fun button(label: String, onClick: () -> Unit) = Button(context).apply {
        text = label; isAllCaps = false; setTextColor(FG); setTextSize(TypedValue.COMPLEX_UNIT_SP, sp(16f))
        background = focusRing(); minHeight = dp(48); minimumHeight = dp(48)
        isFocusable = true
        setOnClickListener { onClick() }
        layoutParams = LinearLayout.LayoutParams(-2, -2).apply { marginStart = dp(12) }
    }

    /** Focus is a thick light border, not only a colour change. */
    private fun focusRing() = StateListDrawable().apply {
        fun shape(fill: Int, stroke: Int, w: Int) = GradientDrawable().apply {
            setColor(fill); cornerRadius = dp(8).toFloat(); setStroke(dp(w), stroke)
        }
        addState(intArrayOf(android.R.attr.state_focused), shape(FILL, Color.WHITE, 4))
        addState(intArrayOf(-android.R.attr.state_enabled), shape(0xFF1B1F27.toInt(), 0xFF2B313C.toInt(), 1))
        addState(intArrayOf(), shape(FILL, 0xFF4A5566.toInt(), 1))
    }

    companion object {
        const val BG = 0xFF0A0C0F.toInt()
        const val BAR = 0xFF11151B.toInt()
        const val FG = 0xFFE8ECF1.toInt()
        const val MUTED = 0xFFB4BDCA.toInt()
        const val ACCENT = 0xFF6AA6FF.toInt()
        const val FILL = 0xFF1E2430.toInt()
    }
}

