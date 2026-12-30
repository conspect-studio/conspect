package studio.conspect.cast.tv.link

import android.app.AlertDialog
import android.content.Context
import android.os.Build
import android.text.SpannableStringBuilder
import android.text.Spanned
import android.text.style.ForegroundColorSpan
import android.text.style.RelativeSizeSpan
import android.text.style.StyleSpan
import android.view.WindowInsets
import android.content.res.ColorStateList
import android.widget.ImageView
import android.widget.FrameLayout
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
    /** True only for the debug fixture: its active state is a pure simulation and must say so. */
    private val simulated: Boolean = false,
    private val onOfflineSetup: (() -> Unit)? = null,
    /** Phone and tablet: sign in to connect to engines (#1070 connected flow). Never on TV, never in the fixture. */
    private val onSignIn: (() -> Unit)? = null,
    private val sink: (LinkEvent) -> Unit,
) {
    val root = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL; setBackgroundColor(BG)
        // Real system-bar, display-cutout and gesture insets; TV also keeps an overscan-safe margin.
        setOnApplyWindowInsetsListener { _, ins -> applyInsets(ins); ins }
    }
    private var accept: Button? = null
    private val guard = PressGuard(PressGuard.ACCEPT_HOLD_MS)
    private var scrollView: ScrollView? = null
    private var rejectButton: Button? = null
    private val tv get() = form == FormFactor.TV
    private val pad get() = if (tv) dp(40) else dp(16)
    private fun dp(v: Int) = (v * context.resources.displayMetrics.density).toInt()
    private fun sp(v: Float) = if (tv) v * 1.5f else v

    /** Applies the platform insets as padding so no text or action sits under a bar, cutout or gesture area. */
    fun applyInsets(ins: WindowInsets) {
        var l: Int; var tp: Int; var r: Int; var bt: Int
        @Suppress("DEPRECATION")
        when {
            Build.VERSION.SDK_INT >= 30 -> {
                val i = ins.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout() or WindowInsets.Type.systemGestures())
                l = i.left; tp = i.top; r = i.right; bt = i.bottom
            }
            else -> {
                l = ins.systemWindowInsetLeft; tp = ins.systemWindowInsetTop; r = ins.systemWindowInsetRight; bt = ins.systemWindowInsetBottom
                if (Build.VERSION.SDK_INT >= 29) { // API 29 has gesture insets as their own field
                    val g = ins.systemGestureInsets
                    l = maxOf(l, g.left); tp = maxOf(tp, g.top); r = maxOf(r, g.right); bt = maxOf(bt, g.bottom)
                }
                if (Build.VERSION.SDK_INT >= 28) ins.displayCutout?.let {
                    l = maxOf(l, it.safeInsetLeft); tp = maxOf(tp, it.safeInsetTop); r = maxOf(r, it.safeInsetRight); bt = maxOf(bt, it.safeInsetBottom)
                }
            }
        }
        val safeH = if (tv) dp(48) else 0; val safeV = if (tv) dp(27) else 0
        safe = Safe(maxOf(l, safeH), maxOf(tp, safeV), maxOf(r, safeH), maxOf(bt, safeV))
        applySafe()
    }

    /** Resolved safe-area insets. The action bar spans the full width; only its content is inset. */
    data class Safe(val left: Int = 0, val top: Int = 0, val right: Int = 0, val bottom: Int = 0)
    var safe = Safe(); private set
    private var barOuter: LinearLayout? = null
    private var barPinned = true
    private var headerView: LinearLayout? = null

    private fun applySafe() {
        root.setPadding(0, safe.top, 0, 0)
        headerView?.setPadding(pad + safe.left, dp(8), pad + safe.right, dp(4))
        // Inline TV actions: the unsafe bottom strip is excluded from the viewport itself (clipping and coverage),
        // so the action container adds no second bottom padding.
        scrollView?.setPadding(safe.left, 0, safe.right, if (barPinned) 0 else safe.bottom)
        scrollView?.clipToPadding = true
        if (barPinned) barOuter?.setPadding(pad + safe.left, dp(10), pad + safe.right, dp(10) + safe.bottom)
        else barOuter?.setPadding(0, dp(16), 0, 0)
    }

    /** [reviewing] shows the exact-rights approval; otherwise a pending link shows a card that opens it. */
    fun render(s: LinkState, reviewing: Boolean, onReturn: (() -> Unit)? = null) {
        detach()
        current = s
        root.removeAllViews(); headerView = null; accept = null; rejectButton = null; scrollView = null; hint = null; ready = null; barOuter = null
        val scroll = ScrollView(context).apply { isFillViewport = true; isVerticalScrollBarEnabled = true }
        scrollView = scroll
        val body = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL; setPadding(pad, dp(12), pad, dp(12)) }
        val bar = LinearLayout(context).apply {
            orientation = if (form == FormFactor.PHONE) LinearLayout.VERTICAL else LinearLayout.HORIZONTAL
            gravity = Gravity.END
        }
        val outer = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL; setBackgroundColor(BAR); addView(bar, LinearLayout.LayoutParams(-1, -2)) }
        barOuter = outer
        val fixedHeader = tv && s.phase == Phase.PENDING && reviewing
        if (fixedHeader) {
            // TV: brand and title stay put above the scroller, inside the title-safe insets, outside the fade.
            val header = column().apply { setPadding(pad, dp(8), pad, dp(4)); addView(brandRow()); addView(tv(context.getString(R.string.shell_approve_title), 30f, FG, true).apply { setPadding(0, dp(6), 0, 0) }) }
            headerView = header; root.addView(header, LinearLayout.LayoutParams(-1, -2))
        } else if (s.phase == Phase.LINKED || (s.phase == Phase.PENDING && reviewing)) body.addView(brandRow().apply { setPadding(0, 0, 0, dp(8)) })
        when {
            s.phase == Phase.PENDING && reviewing -> approval(s, body, bar)
            s.phase == Phase.PENDING -> pendingCard(s, body, bar)
            s.phase == Phase.LINKED -> linked(s, body, bar)
            else -> unlinked(body)
        }
        // Keep this separate from approval actions so it does not change their order or width.
        if (onReturn != null && !tv && !simulated) {
            outer.addView(button(context.getString(R.string.return_to_broadcast), primary = true, onClick = onReturn),
                LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(8) })
        }
        body.setPadding(pad, dp(12), pad, dp(28))
        scroll.addView(body)
        scroll.isVerticalFadingEdgeEnabled = true; scroll.setFadingEdgeLength(dp(28)) // a cut row reads as "more below"
        root.addView(scroll, LinearLayout.LayoutParams(-1, 0, 1f))
        barPinned = true
        if (bar.childCount > 0 || outer.childCount > 1) {
            root.addView(outer, LinearLayout.LayoutParams(-1, -2))
        } else barOuter = null
        applySafe()
        if (s.phase == Phase.PENDING && reviewing) trackReading(scroll, body, s)
        root.requestApplyInsets()
    }

    /** Adds an action to the pinned bar: full width and stacked on phones, equal and large side by side elsewhere. */
    private fun action(bar: LinearLayout, b: Button) {
        b.layoutParams = if (form == FormFactor.PHONE) LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(8) }
        else LinearLayout.LayoutParams(0, -2, 1f).apply { if (bar.childCount > 0) marginStart = dp(12) }
        bar.addView(b)
    }

    /** Enables or disables Accept in place so revealing a row never rebuilds the scroll position. */
    fun updateAccept(enabled: Boolean) { accept?.isEnabled = enabled; showAcceptLabel(enabled) }

    private fun showAcceptLabel(enabled: Boolean) {
        hint?.visibility = if (enabled) View.INVISIBLE else View.VISIBLE
        ready?.visibility = if (enabled) View.VISIBLE else View.INVISIBLE
    }
    private var ready: TextView? = null
    private var hint: TextView? = null
    private var summary: LinearLayout? = null

    /** The Conspect identity (mark + wordmark), shared by every screen. */
    private fun brandRow() = LinearLayout(context).apply {
        orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL
        addView(ImageView(context).apply { setImageResource(R.drawable.conspect_mark); importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO },
            LinearLayout.LayoutParams(dp(if (tv) 48 else 36), dp(if (tv) 48 else 36)).apply { marginEnd = dp(12) })
        addView(tv(context.getString(R.string.idle_wordmark), if (tv) 24f else 20f, FG, true))
    }

    private fun unlinked(body: LinearLayout) {
        body.addView(brandRow())
        title(body, R.string.shell_unlinked_title)
        val setup = onOfflineSetup?.takeUnless { tv || simulated }
        if (setup == null) text(body, R.string.shell_unlinked_body) else {
            text(body, R.string.offline_entry_description)
            val entry = button(context.getString(R.string.offline_entry_label), primary = true, onClick = setup)
            val width = if (form == FormFactor.TABLET) dp(320) else LinearLayout.LayoutParams.MATCH_PARENT
            body.addView(entry, LinearLayout.LayoutParams(width, -2).apply { topMargin = dp(16) })
        }
        val panel = column().apply {
            background = card(); setPadding(dp(16), dp(14), dp(16), dp(14))
            layoutParams = LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(20) }
            addView(tv(context.getString(R.string.shell_unconfigured), 18f, ACCENT, true))
        }
        body.addView(panel)
        if (setup != null) text(body, R.string.shell_unlinked_body)
        onSignIn?.takeUnless { tv || simulated }?.let { go ->
            val entry = button(context.getString(R.string.connected_sign_in), onClick = go)
            val width = if (form == FormFactor.TABLET) dp(320) else LinearLayout.LayoutParams.MATCH_PARENT
            body.addView(entry, LinearLayout.LayoutParams(width, -2).apply { topMargin = dp(16) })
        }
    }

    private fun pendingCard(s: LinkState, body: LinearLayout, bar: LinearLayout) {
        title(body, R.string.shell_pending_title)
        text(body, R.string.shell_pending_body)
        status(body, R.string.shell_pending_status)
        bar.addView(button(context.getString(R.string.shell_review)) { onReview() })
    }

    /** One labelled card per instance with all of its rights; every row is its own tracked line of evidence. */
    private fun instanceGroup(i: InstanceOffer, review: Boolean): LinearLayout {
        fun key(k: ReviewKind, s: String) = if (review) ReviewItem(k, s) else null
        val c = column().apply { background = card(); setPadding(dp(14), dp(10), dp(14), dp(10)) }
        c.layoutParams = LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(8) }
        c.addView(small(R.string.shell_label_instance))
        c.addView(line(context.getString(R.string.shell_instance_id, i.label, i.id), key(ReviewKind.INSTANCE, i.id), bold = true))
        c.addView(small(R.string.shell_label_may).apply { setPadding(0, dp(8), 0, 0) })
        for (r in Right.values()) if (r in i.rights) c.addView(line("\u2713 " + context.getString(rightLabel(r)), key(ReviewKind.RIGHT, "${i.id}/${r.name}")))
        return c
    }

    private fun small(id: Int) = tv(context.getString(id).uppercase(), 13f, MUTED, false)
    private fun line(s: String, key: ReviewItem?, bold: Boolean = false) =
        tv(s, 18f, FG, bold).apply { tag = key; setPadding(0, dp(if (tv) 1 else 4), 0, dp(if (tv) 1 else 4)) }

    private fun approval(s: LinkState, body: LinearLayout, bar: LinearLayout) {
        val o = s.offer!!
        if (!tv) title(body, R.string.shell_approve_title)
        if (s.grant != null) text(body, R.string.shell_approve_adds)
        text(body, R.string.shell_approve_lead)
        val identity = LinearLayout(context).apply { orientation = if (tv) LinearLayout.HORIZONTAL else LinearLayout.VERTICAL }
        fun idCol(label: Int, value: String, k: ReviewItem) = column().apply { addView(small(label)); addView(line(value, k)) }
        identity.addView(idCol(R.string.shell_label_approved_by, cleanText(o.account), ReviewItem(ReviewKind.ACCOUNT, "")),
            if (tv) LinearLayout.LayoutParams(0, -2, 1f) else LinearLayout.LayoutParams(-1, -2))
        identity.addView(idCol(R.string.shell_label_org, cleanText(o.org), ReviewItem(ReviewKind.ORG, "")),
            if (tv) LinearLayout.LayoutParams(0, -2, 1f) else LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(8) })
        if (tv) {
            // One summary panel (the Review focus target): identity across the top, then each instance beside its rights.
            val panel = column().apply { background = summaryRing(); setPadding(dp(20), dp(10), dp(20), dp(10)) }
            panel.layoutParams = LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(12) }
            panel.addView(identity)
            for (i in o.instances) {
                val row = LinearLayout(context).apply { orientation = LinearLayout.HORIZONTAL; setPadding(0, dp(8), 0, 0) }
                row.addView(column().apply { addView(small(R.string.shell_label_instance)); addView(line(context.getString(R.string.shell_instance_id, i.label, i.id), ReviewItem(ReviewKind.INSTANCE, i.id), bold = true)) }, LinearLayout.LayoutParams(0, -2, 1f))
                row.addView(column().apply {
                    addView(small(R.string.shell_label_may))
                    for (r in Right.values()) if (r in i.rights) addView(line("\u2713 " + context.getString(rightLabel(r)), ReviewItem(ReviewKind.RIGHT, "${i.id}/${r.name}")))
                }, LinearLayout.LayoutParams(0, -2, 1f))
                panel.addView(row)
            }
            summary = panel
            body.addView(panel)
        } else {
            val idCard = column().apply { background = card(); setPadding(dp(14), dp(10), dp(14), dp(10)) }
            idCard.layoutParams = LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(8) }
            idCard.addView(identity)
            body.addView(idCard)
            for (i in o.instances) body.addView(instanceGroup(i, true))
        }
        body.addView(note(R.string.shell_approve_default_off).apply { tag = ReviewItem(ReviewKind.DISCLOSURE, "") })
        val reject = button(context.getString(R.string.shell_reject)) { sink(LinkEvent.Reject) }
        rejectButton = reject
        val acc = button(context.getString(R.string.shell_accept), primary = true) { if (!tv) sink(LinkEvent.Accept) }
        acc.isEnabled = s.canAccept
        accept = acc
        // The reason Accept is off sits in the pinned bar, always on screen with the buttons it explains.
        fun slotLabel(id: Int, color: Int) = tv(context.getString(id), if (tv) 18f else 15f, color, true).apply { setPadding(0, 0, 0, dp(8)) }
        hint = slotLabel(R.string.shell_accept_hint, ACCENT)
        ready = slotLabel(R.string.shell_accept_ready, FG)
        // Both labels share one frame, so its height is the taller one and enabling never moves the footer.
        val slot = FrameLayout(context).apply { addView(hint); addView(ready) }
        (bar.parent as LinearLayout).addView(slot, 0)
        showAcceptLabel(s.canAccept)
        if (tv) tvKeys(body, reject, acc)
        action(bar, reject); action(bar, acc)
    }

    /**
     * TV approval keys (TvNav table). Review is the scrolling body; every D-pad key is consumed, so the platform never
     * searches for a neighbour (and so never lands on Accept). Accept fires only through [PressGuard].
     */
    private fun tvKeys(body: LinearLayout, reject: Button, acc: Button) {
        val scroll = scrollView!!
        scroll.isFocusable = true; scroll.isFocusableInTouchMode = true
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
        scroll.setOnFocusChangeListener { _, has -> summary?.isActivated = has }
        scroll.requestFocus()
        summary?.isActivated = scroll.hasFocus()
    }

    private fun linked(s: LinkState, body: LinearLayout, bar: LinearLayout) {
        val g = s.grant!!
        val left = column(); val right = column()
        title(left, R.string.shell_linked_title)
        left.addView(card(R.string.shell_label_org, context.getString(R.string.shell_linked_org, cleanText(g.org), cleanText(g.account)), null))
        for (i in g.instances) left.addView(instanceGroup(i, false))
        heading(right, R.string.shell_screens)
        if (s.inventory.screens.isEmpty()) text(right, R.string.shell_no_screens)
        for (d in s.inventory.screens) {
            val state = if (d.availability == Availability.AVAILABLE) R.string.shell_screen_available else R.string.shell_screen_unavailable
            right.addView(card(0, cleanText(d.label) + " \u00B7 " + context.getString(state), null))
        }
        heading(right, R.string.shell_sources)
        val sharable = g.instances.filter { i -> i.rights.any { it != Right.SCREEN } }
        if (sharable.isEmpty()) text(right, R.string.shell_no_sources)
        for (i in sharable) {
            right.addView(card(R.string.shell_label_destination, context.getString(R.string.shell_instance_id, i.label, i.id), null, bold = true))
            for (k in SourceKind.values()) if (k.right in i.rights) {
                val key = SourceKey(i.id, k)
                val name = if (k == SourceKind.CAMERA) R.string.shell_camera else R.string.shell_microphone
                val sw = Switch(context).apply {
                    setText(name); setTextColor(FG); setTextSize(TypedValue.COMPLEX_UNIT_SP, sp(18f))
                    isChecked = key in s.selected
                    isEnabled = k in s.inventory.sources && key !in s.denied && s.active == null
                    background = cardRing(); isFocusable = true; setPadding(dp(14), dp(12), dp(14), dp(12)); minHeight = dp(56)
                    setOnCheckedChangeListener { _, on -> if (on != (key in s.selected)) sink(LinkEvent.Select(key, on)) }
                }
                right.addView(sw, LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(8) })
                // Explicit default: every source is off until chosen, and nothing runs until Start.
                text(right, context.getString(when {
                    s.active?.let { it.instanceId == i.id && k in it.sources } == true -> if (simulated) R.string.shell_running_simulated else R.string.shell_running
                    k !in s.inventory.sources -> R.string.shell_source_unavailable
                    key in s.denied -> R.string.shell_denied
                    key in s.selected -> R.string.shell_selected_not_started
                    else -> R.string.shell_off_default
                }, context.getString(name)))
                if (key in s.denied) {
                    val clear = button(context.getString(R.string.shell_clear_denial)) {
                        confirm(R.string.shell_clear_title, context.getString(R.string.shell_clear_body, cleanText(i.label), context.getString(name)), R.string.shell_clear_denial) { sink(LinkEvent.ClearDenial(key)) }
                    }
                    clear.setPadding(dp(if (tv) 32 else 20), dp(10), dp(if (tv) 32 else 20), dp(10))
                    clear.setPadding(dp(if (tv) 32 else 20), dp(10), dp(if (tv) 32 else 20), dp(10))
                    clear.layoutParams = LinearLayout.LayoutParams(-2, -2).apply { topMargin = dp(6) }
                    right.addView(clear)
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
            right.addView(tv(context.getString(R.string.shell_sharing, what, dest) + if (simulated) " " + context.getString(R.string.shell_simulated_tag) else "", 20f, ACCENT, true).apply { setPadding(0, dp(16), 0, 0) })
            action(bar, button(context.getString(R.string.shell_stop), primary = true) { sink(LinkEvent.Stop(StopReason.LOCAL_STOP)) })
        } else {
            val dest = g.instances.firstOrNull { it.id == s.destination }
            if (dest != null) right.addView(card(R.string.shell_label_start_to, context.getString(R.string.shell_instance_id, dest.label, dest.id), null, bold = true))
            val chosen = s.selected.filter { it.instanceId == s.destination }.map { it.kind }.toSet()
            val start = button(context.getString(R.string.shell_start), primary = true) { dest?.let { confirmStart(it, chosen) } }
            val camKey = dest?.let { SourceKey(it.id, SourceKind.CAMERA) }
            val startable = dest != null && camKey != null && SourceKind.CAMERA in chosen && SourceKind.CAMERA in s.inventory.sources && camKey !in s.denied
            start.isEnabled = captureAvailable && startable
            if (captureAvailable && sharable.isNotEmpty() && !startable) text(right, R.string.shell_start_needs_camera)
            // The short pinned label keeps the target in its accessible name.
            if (dest != null) start.contentDescription = context.getString(R.string.shell_start_to, dest.label, dest.id)
            if (!captureAvailable && sharable.isNotEmpty()) text(right, R.string.shell_capture_unavailable)
            action(bar, button(context.getString(R.string.shell_forget)) {
                confirm(R.string.shell_forget_title, context.getString(R.string.shell_forget_body, g.instances.joinToString("; ") { "${it.label} (${it.id})" }), R.string.shell_forget_confirm, danger = true) { sink(LinkEvent.Forget) }
            })
            if (sharable.isNotEmpty()) action(bar, start) // a receive-only grant has nothing to start
        }
    }

    private var current = LinkState()
    private var startDialog: AlertDialog? = null

    /** Identity of the one armed confirmation. Bumped on every show, detach, render and dismissal. */
    private var dialogToken = 0

    /**
     * Start asks first. The dialog shows the exact label, ID and chosen sources in a scrolling body. Its Start button
     * is armed by a manual listener (no framework auto-dismiss/queue) and enabled only while the whole target block
     * has been seen in the *current* layout; any size change withdraws the evidence and disables it again. It
     * commits only if this exact dialog is still the live one, the render generation is unchanged, and the current
     * selection still equals the shown snapshot (destination, ID text and sources).
     */
    private fun confirmStart(dest: InstanceOffer, sources: Set<SourceKind>) {
        closeStartDialog()
        val token = dialogToken
        val shownGeneration = generation
        val names = sources.joinToString(" + ") { context.getString(if (it == SourceKind.CAMERA) R.string.shell_camera else R.string.shell_microphone) }
        val snapshotText = context.getString(R.string.shell_start_confirm_target, dest.label, dest.id)
        val target = tv(snapshotText, 18f, FG, true).apply { tag = "target" }
        val what = tv(context.getString(R.string.shell_start_confirm_sources, names), 16f, MUTED, false)
        val col = column().apply { setPadding(dp(24), dp(8), dp(24), dp(8)); addView(what); addView(target) }
        val scroll = ScrollView(context).apply { addView(col) }
        val d = AlertDialog.Builder(context, R.style.ShellDialog).setTitle(R.string.shell_start_confirm_title).setView(scroll)
            .setNegativeButton(R.string.shell_cancel, null)
            .setPositiveButton(R.string.shell_start, null) // real handler is installed after show()
            .create()
        startDialog = d
        d.setOnDismissListener { if (startDialog === d) { dialogToken++; startDialog = null } }
        d.show()
        val cancel = d.getButton(AlertDialog.BUTTON_NEGATIVE); val ok = d.getButton(AlertDialog.BUTTON_POSITIVE)
        for (b in listOfNotNull(cancel, ok)) { b.isAllCaps = false; b.setTextColor(if (b === ok) ON_PRIMARY else FG); b.background = ring(b === ok); b.minHeight = dp(48); b.setTextSize(TypedValue.COMPLEX_UNIT_SP, sp(20f)) }
        fun live() = startDialog === d && dialogToken == token && shownGeneration == generation && d.isShowing
        polishDialog(d)
        ok.isEnabled = false
        val seen = Coverage(); val key = ReviewItem(ReviewKind.INSTANCE, dest.id)
        var size = Triple(0, 0, 0)
        /** Re-reads the live geometry. Returns false when the layout signature changed since the last look (evidence withdrawn). */
        fun check(): Boolean {
            if (!live()) return false
            val now = Triple(scroll.width, scroll.height, target.height)
            var stable = true
            if (size != now) { if (size != Triple(0, 0, 0)) { seen.reset(); ok.isEnabled = false; stable = false }; size = now }
            if (scroll.height > 0 && target.height > 0) {
                val y = col.top + target.top
                seen.observe(key, target.height, scroll.scrollY - y, scroll.scrollY + scroll.height - y)
            }
            ok.isEnabled = stable && seen.isRead(key) // reversible: recomputed from current evidence only
            return stable
        }
        ok.setOnClickListener {
            if (!live()) return@setOnClickListener // a stale dialog is fully inert: no emit, no effect on a newer one
            // A click may have been queued before a resize: refresh against the live layout first, never old geometry.
            val stable = check()
            if (!stable || !ok.isEnabled || scroll.isLayoutRequested || target.isLayoutRequested) return@setOnClickListener
            val c = current
            val same = c.active == null && c.destination == dest.id &&
                c.selected.filter { it.instanceId == dest.id }.map { it.kind }.toSet() == sources &&
                c.grant?.instances?.firstOrNull { it.id == dest.id }?.let { context.getString(R.string.shell_start_confirm_target, it.label, it.id) } == snapshotText
            dialogToken++            // disarm: a second tap or a queued duplicate can never emit again
            closeStartDialog()
            if (same) sink(LinkEvent.Start(dest.id, true))
        }
        scroll.setOnScrollChangeListener { _, _, _, _, _ -> check() }
        val l = android.view.ViewTreeObserver.OnGlobalLayoutListener { check() }
        scroll.viewTreeObserver.addOnGlobalLayoutListener(l)
        d.setOnDismissListener {
            if (scroll.viewTreeObserver.isAlive) scroll.viewTreeObserver.removeOnGlobalLayoutListener(l)
            scroll.setOnScrollChangeListener(null)
            if (startDialog === d) { dialogToken++; startDialog = null }
        }
        cancel?.requestFocus()
    }

    /** Equal-width buttons with a gap, Cancel first; title and body share one left edge. */
    private fun polishDialog(d: AlertDialog) {
        val cancel = d.getButton(AlertDialog.BUTTON_NEGATIVE); val ok = d.getButton(AlertDialog.BUTTON_POSITIVE)
        if (tv) cancel?.isFocusableInTouchMode = true // a TV dialog always opens with visible focus on Cancel
        for (b in listOfNotNull(cancel, ok)) b.setPadding(dp(if (tv) 28 else 16), dp(10), dp(if (tv) 28 else 16), dp(10))
        cancel?.let { if (it.id == View.NO_ID) it.id = View.generateViewId() }; ok?.let { if (it.id == View.NO_ID) it.id = View.generateViewId() }
        for (b in listOfNotNull(cancel, ok)) {
            b.minWidth = dp(112); b.minimumWidth = dp(112)
            (b.layoutParams as? ViewGroup.MarginLayoutParams)?.let { it.marginStart = dp(12); it.marginEnd = dp(4); b.layoutParams = it }
        }
        (cancel?.parent as? ViewGroup)?.let { row ->
            // Never rely on the platform's button order: Cancel is first in focus and in reading order.
            if (cancel != null && ok != null && row.indexOfChild(ok) < row.indexOfChild(cancel)) {
                val at = row.indexOfChild(ok); row.removeView(cancel); row.addView(cancel, at)
            }
            row.setPadding(dp(24), dp(8), dp(24), dp(16))
        }
        d.findViewById<View>(android.R.id.message)?.setPadding(dp(24), dp(4), dp(24), dp(12))
        cancel?.nextFocusRightId = ok?.id ?: View.NO_ID; ok?.nextFocusLeftId = cancel?.id ?: View.NO_ID
        val titleId = context.resources.getIdentifier("alertTitle", "id", "android")
        d.findViewById<View>(titleId)?.setPadding(dp(24), dp(20), dp(24), dp(8))
        (d.findViewById<View>(titleId)?.parent as? View)?.setPadding(0, 0, 0, 0)
    }

    private fun closeStartDialog() {
        val d = startDialog; startDialog = null; dialogToken++
        d?.dismiss()
    }

    /** Dark, Cancel-first confirmation; the action needs a second, deliberate choice. */
    private fun confirm(title: Int, body: String, action: Int, danger: Boolean = false, run: () -> Unit) {
        val d = AlertDialog.Builder(context, R.style.ShellDialog).setTitle(title).setMessage(body)
            .setNegativeButton(R.string.shell_cancel, null)
            .setPositiveButton(action) { _, _ -> run() }.create()
        d.show()
        val cancel = d.getButton(AlertDialog.BUTTON_NEGATIVE); val ok = d.getButton(AlertDialog.BUTTON_POSITIVE)
        for (b in listOfNotNull(cancel, ok)) { b.isAllCaps = false; b.setTextColor(if (b === ok) ON_PRIMARY else FG); b.background = ring(false); b.minHeight = dp(48); b.setTextSize(TypedValue.COMPLEX_UNIT_SP, sp(20f)) }
        ok?.background = ring(true, danger)
        polishDialog(d)
        cancel?.requestFocus()
    }

    private val coverage = Coverage()
    /** Exact review geometry: every field that changes what a row shows. Equality is field-wise, never a hash. */
    data class Geometry(
        val width: Int, val height: Int,
        val padLeft: Int, val padTop: Int, val padRight: Int, val padBottom: Int,
        val bodyPadBottom: Int, val barHeight: Int, val fontScale: Float,
    )

    private var lastSize: Geometry? = null

    /** Bumped by every [render] and [detach]. A tracker callback from an older generation does nothing at all. */
    private var generation = 0
    private var detachTracker: (() -> Unit)? = null

    /** Unregisters the review tracker and invalidates every callback it handed out. Safe to call repeatedly. */
    fun detach() {
        generation++
        closeStartDialog()
        detachTracker?.invoke(); detachTracker = null
    }

    /**
     * A row counts only when its whole height was seen across the observed viewport spans (tall rows need several
     * scroll positions). Evidence resets, and earlier reading is withdrawn, whenever the layout size changes.
     */
    private fun trackReading(scroll: ScrollView, body: LinearLayout, s: LinkState) {
        coverage.reset(); lastSize = null
        val reported = HashSet<ReviewItem>(s.reviewed)
        val mine = generation
        var baselined = false
        fun check() {
            if (mine != generation || scroll !== scrollView) return // stale renderer: never credit a newer screen
            val size = Geometry(
                scroll.width - scroll.paddingLeft - scroll.paddingRight, scroll.height - scroll.paddingTop - scroll.paddingBottom,
                scroll.paddingLeft, scroll.paddingTop, scroll.paddingRight, scroll.paddingBottom,
                body.paddingBottom, barOuter?.height ?: 0, context.resources.configuration.fontScale,
            )
            if (lastSize != size) {
                lastSize = size
                if (size.width != 0 || size.height != 0) {
                    // First sizing is the baseline; a later change withdraws earlier evidence and credit.
                    if (baselined) { coverage.reset(); reported.clear(); sink(LinkEvent.ReviewReset) }
                    baselined = true
                }
                if (mine != generation) return
            }
            val top = scroll.scrollY + scroll.paddingTop; val bottom = scroll.scrollY + scroll.height - scroll.paddingBottom
            val fresh = HashSet<ReviewItem>()
            fun visit(g: ViewGroup) {
                for (n in 0 until g.childCount) {
                    val v = g.getChildAt(n)
                    val k = v.tag as? ReviewItem
                    if (k != null) {
                        var y = 0; var p: View = v
                        while (p !== body && p.parent is View) { y += p.top; p = p.parent as View }
                        coverage.observe(k, v.height, top - y, bottom - y)
                        if (coverage.isRead(k) && reported.add(k)) fresh += k
                    }
                    if (v is ViewGroup) visit(v)
                }
            }
            visit(body)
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

    /** A labelled card: small caps label over the value, shown whole (wraps, never truncates). */
    private fun card(label: Int, value: String, key: ReviewItem?, bold: Boolean = false): TextView {
        val sb = SpannableStringBuilder()
        if (label != 0) {
            val l = context.getString(label).uppercase()
            sb.append(l).append('\n')
            sb.setSpan(RelativeSizeSpan(0.78f), 0, l.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
            sb.setSpan(ForegroundColorSpan(MUTED), 0, l.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
        }
        val from = sb.length
        sb.append(value)
        if (bold) sb.setSpan(StyleSpan(Typeface.BOLD), from, sb.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
        return tv("", 18f, FG, false).apply {
            text = sb; tag = key; background = card(); setPadding(dp(14), dp(12), dp(14), dp(12))
            layoutParams = LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(8) }
        }
    }

    private fun note(id: Int) = tv(context.getString(id), 18f, MUTED, false).apply {
        background = card(); setPadding(dp(14), dp(12), dp(14), dp(12))
        layoutParams = LinearLayout.LayoutParams(-1, -2).apply { topMargin = dp(12) }
    }

    /** A card that shows the same thick white focus ring as a button when D-pad focus lands on it. */
    private fun cardRing() = StateListDrawable().apply {
        fun shape(stroke: Int, w: Int) = GradientDrawable().apply { setColor(CARD); cornerRadius = dp(12).toFloat(); setStroke(dp(w), stroke) }
        addState(intArrayOf(android.R.attr.state_focused), shape(Color.WHITE, if (tv) 6 else 4))
        addState(intArrayOf(), shape(0xFF2B3340.toInt(), 1))
    }

    /** Summary panel: a strong white ring while the Review panel holds focus (activated), a quiet border otherwise. */
    private fun summaryRing() = StateListDrawable().apply {
        fun shape(stroke: Int, w: Int) = GradientDrawable().apply { setColor(0xFF152036.toInt()); cornerRadius = dp(16).toFloat(); setStroke(dp(w), stroke) }
        addState(intArrayOf(android.R.attr.state_activated), shape(Color.WHITE, 6))
        addState(intArrayOf(), shape(0xFF3A5A9A.toInt(), 2))
    }

    private fun card() = GradientDrawable().apply { setColor(CARD); cornerRadius = dp(12).toFloat(); setStroke(dp(1), 0xFF2B3340.toInt()) }

    private fun tv(s: String, size: Float, color: Int, bold: Boolean) = TextView(context).apply {
        text = s; setTextColor(color); setTextSize(TypedValue.COMPLEX_UNIT_SP, sp(size))
        if (bold) setTypeface(typeface, Typeface.BOLD)
        ellipsize = null; maxLines = Int.MAX_VALUE
        textDirection = View.TEXT_DIRECTION_LOCALE
    }

    private fun button(label: String, primary: Boolean = false, onClick: () -> Unit) = Button(context).apply {
        text = label; isAllCaps = false; gravity = Gravity.CENTER
        setTextColor(ColorStateList(arrayOf(intArrayOf(-android.R.attr.state_enabled), intArrayOf()),
            intArrayOf(DISABLED_TEXT, if (primary) ON_PRIMARY else FG)))
        setTextSize(TypedValue.COMPLEX_UNIT_SP, sp(if (tv) 20f else 17f))
        background = ring(primary); minHeight = dp(if (tv) 64 else 52); minimumHeight = dp(if (tv) 64 else 52)
        setPadding(dp(16), dp(10), dp(16), dp(10))
        isFocusable = true
        setOnClickListener { onClick() }
        layoutParams = LinearLayout.LayoutParams(-2, -2)
    }

    /** Focus is a thick white ring inside a dark halo, not only a colour change. */
    private fun ring(primary: Boolean, danger: Boolean = false) = StateListDrawable().apply {
        val fill = if (danger) DANGER else if (primary) PRIMARY else FILL
        fun shape(f: Int, stroke: Int, w: Int) = GradientDrawable().apply {
            setColor(f); cornerRadius = dp(12).toFloat(); setStroke(dp(w), stroke)
        }
        addState(intArrayOf(android.R.attr.state_focused, android.R.attr.state_enabled), shape(fill, Color.WHITE, if (tv) 6 else 4))
        addState(intArrayOf(-android.R.attr.state_enabled), shape(DISABLED_FILL, 0xFF3A4352.toInt(), 1))
        addState(intArrayOf(), shape(fill, if (primary) fill else 0xFF4A5566.toInt(), 1))
    }

    companion object {
        const val BG = 0xFF0A0C0F.toInt()
        const val BAR = 0xFF11151B.toInt()
        const val FG = 0xFFE8ECF1.toInt()
        const val MUTED = 0xFFB4BDCA.toInt()
        const val ACCENT = 0xFF6AA6FF.toInt()
        const val FILL = 0xFF1E2430.toInt()
        const val CARD = 0xFF141A24.toInt()
        const val PRIMARY = 0xFF6AA6FF.toInt()
        const val DANGER = 0xFFFF9C94.toInt()
        const val DISABLED_FILL = 0xFF1B1F27.toInt()
        const val DISABLED_TEXT = 0xFFA9B3C2.toInt()
        const val ON_PRIMARY = 0xFF08111F.toInt()
    }
}
