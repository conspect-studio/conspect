package studio.conspect.cast.tv.iso.ui

import android.app.Activity
import android.content.res.ColorStateList
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.StateListDrawable
import android.os.Build
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.LinearLayout.LayoutParams
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import studio.conspect.cast.tv.R
import kotlin.math.roundToInt

internal const val INK = 0xff0a0c10.toInt()
internal const val WHITE = 0xffedf1f7.toInt()
internal const val BLUE = 0xff6aa6ff.toInt()
internal const val GREEN = 0xff4cda98.toInt()
internal const val RED = 0xffff7e7e.toInt()
internal const val AMBER = 0xffffc05b.toInt()
private const val BODY = 0xffbec6d3.toInt()
private const val CARD = 0xff181d27.toInt()
private const val EDGE = 0xff363f4d.toInt()

/** The scrollable content and pinned action are separate so Stop stays reachable at 200% type. */
internal class IsoViews(private val host: Activity, split: Boolean = false) {
    private val config = host.resources.configuration
    private val large = config.fontScale > 1.25f || config.screenWidthDp < 350
    val wide = split && config.screenWidthDp >= 700 && !large
    fun dp(value: Int) = (value * host.resources.displayMetrics.density).roundToInt()
    private fun box(vertical: Boolean = true) = LinearLayout(host).apply {
        orientation = if (vertical) LinearLayout.VERTICAL else LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
    }
    private val root = box(!wide).apply {
        setBackgroundColor(INK)
        fitsSystemWindows = true
        clipToPadding = false
    }
    val content = box()
    val details = if (wide) box() else content
    private val actions = if (wide) box() else root
    private val scroll = scroll(content)
    private fun scroll(body: LinearLayout) = ScrollView(host).apply {
        addView(body, MATCH_PARENT, WRAP_CONTENT)
        isVerticalScrollBarEnabled = false
        body.setPadding(dp(20), dp(12), dp(20), dp(12))
    }

    init {
        if (wide) {
            root.addView(scroll, LayoutParams(0, MATCH_PARENT, 1.6f))
            root.addView(actions, LayoutParams(0, MATCH_PARENT, 1f))
            actions.addView(scroll(details), LayoutParams(MATCH_PARENT, 0, 1f))
        } else {
            root.addView(scroll, LayoutParams(MATCH_PARENT, 0, 1f))
        }
    }

    fun show() = host.setContentView(root)

    /** Keep the scrolling form and fixed action on the same axis, inside the safe window. */
    fun showSetupColumn() {
        if (config.screenWidthDp <= 560) return show()
        root.fitsSystemWindows = false
        val frame = object : FrameLayout(host) {
            override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
                val available = MeasureSpec.getSize(widthMeasureSpec) - paddingLeft - paddingRight
                root.layoutParams.width = available.coerceIn(0, dp(560))
                super.onMeasure(widthMeasureSpec, heightMeasureSpec)
            }
        }.apply {
            setBackgroundColor(INK)
            fitsSystemWindows = true
            addView(root, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT, Gravity.CENTER_HORIZONTAL))
        }
        host.setContentView(frame)
    }
    fun top() { scroll.post { scroll.scrollTo(0, 0) } }

    fun pinnedStatus() = box().also {
        it.setPadding(dp(20), dp(8), dp(20), dp(8))
        actions.addView(it, 0, LayoutParams(MATCH_PARENT, WRAP_CONTENT))
    }

    private fun shape(fill: Int, stroke: Int = EDGE, radius: Int = 14, width: Int = 1) =
        GradientDrawable().apply {
            setColor(fill)
            cornerRadius = dp(radius).toFloat()
            setStroke(dp(width), stroke)
        }

    internal fun states(fill: Int, border: Int, radius: Int) = StateListDrawable().apply {
        addState(intArrayOf(android.R.attr.state_focused), shape(fill, Color.WHITE, radius, 3))
        addState(intArrayOf(android.R.attr.state_pressed), shape(EDGE, BLUE, radius, 2))
        addState(intArrayOf(), shape(fill, border, radius))
    }

    fun <T : View> add(parent: LinearLayout, child: T, gap: Int = 12, weight: Float = 0f): T {
        val row = parent.orientation == LinearLayout.HORIZONTAL
        val width = if (!row) MATCH_PARENT else if (weight > 0) 0 else WRAP_CONTENT
        parent.addView(child, LayoutParams(width, WRAP_CONTENT, weight).apply {
            if (row) marginStart = dp(gap) else topMargin = dp(gap)
        })
        return child
    }

    fun text(parent: LinearLayout, label: String, color: Int = BODY, size: Int = 16,
             bold: Boolean = false, gap: Int = 12, weight: Float = 0f) =
        add(parent, TextView(host).apply {
            text = label
            setTextColor(color)
            textSize = size.toFloat()
            if (bold) setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setLineSpacing(0f, 1.12f)
        }, gap, weight)

    fun card(parent: LinearLayout, fill: Int = CARD) = add(parent, box().apply {
        background = shape(fill, if (fill == CARD) EDGE else fill)
        setPadding(dp(16), dp(13), dp(16), dp(13))
    }, 16)

    fun button(parent: LinearLayout, label: String, fill: Int = INK, enabled: Boolean = true,
               gap: Int = 10, weight: Float = 0f, link: Boolean = false, action: () -> Unit): Button =
        add(parent, Button(host).apply {
            id = View.generateViewId()
            isAllCaps = false
            text = label
            textSize = 16f
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
            setTextColor(when {
                !enabled -> BODY
                link -> BLUE
                fill == INK -> WHITE
                else -> INK
            })
            background = states(if (enabled) fill else CARD, if (link || (enabled && fill != INK)) fill else EDGE, 48)
            stateListAnimator = null
            minWidth = 0
            minHeight = dp(if (link) 48 else 54)
            setPadding(dp(6), dp(9), dp(6), dp(9))
            isEnabled = enabled
            setOnClickListener { if (it.acceptsInput()) action() }
        }, gap, weight)

    // A queued performClick can outlive the setup screen or an individual replaced button.
    private fun View.acceptsInput() = isAttachedToWindow && isShown && isEnabled

    /** The timer and Stop live outside the scrolling preview and details, even at large type. */
    fun recordingBanner(): Pair<TextView, TextView> {
        val bar = box(large || (wide && config.screenWidthDp < 880)).apply {
            background = shape(0xff301a21.toInt(), 0xff301a21.toInt())
            setPadding(dp(14), dp(10), dp(14), dp(10))
        }
        actions.addView(bar, 0, LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply {
            setMargins(dp(20), dp(12), dp(20), 0)
        })
        val label = text(bar, "●  Recording", RED, 17, true, 0,
            if (bar.orientation == LinearLayout.HORIZONTAL) 1f else 0f)
        val time = text(bar, "", WHITE, if (large) 20 else 24, true, 0)
        time.fontFeatureSettings = "tnum"
        bar.visibility = View.GONE
        return label to time
    }

    private var primaryButton: Button? = null
    fun primary(label: String, enabled: Boolean = true, color: Int = BLUE, focus: Boolean = true, action: () -> Unit): Button {
        primaryButton?.let(actions::removeView)
        val button = button(actions, label, color, enabled, 0, action = action)
        primaryButton = button
        (button.layoutParams as LayoutParams).setMargins(dp(20), dp(6), dp(20), dp(16))
        if (enabled && focus && !root.isInTouchMode) button.requestFocus()
        return button
    }

    fun header(title: String, link: String? = null, action: () -> Unit = {}): TextView {
        val bar = add(content, box(large), 0)
        val brand = text(bar, "Conspect", WHITE, 18, true, 0, if (large) 0f else 1f)
        brand.gravity = Gravity.CENTER_VERTICAL
        val mark = host.getDrawable(R.drawable.conspect_mark)?.apply { setBounds(0, 0, dp(30), dp(30)) }
        brand.setCompoundDrawablesRelative(mark, null, null, null)
        brand.compoundDrawablePadding = dp(10)
        brand.minimumHeight = dp(48)
        if (link != null) button(bar, link, gap = 0, link = !large, action = action)
        return text(content, title, WHITE, 28, true, 6).apply {
            if (Build.VERSION.SDK_INT >= 28) isAccessibilityHeading = true
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
    }

    fun mode() {
        val modes = add(content, box(large), 16)
        button(modes, "Share", enabled = false, gap = 0, weight = 1f) {}
        button(modes, "✓ Record ISO", BLUE, gap = 6, weight = 1.55f) {}.isSelected = true
        button(modes, "Both", enabled = false, gap = 6, weight = 1f) {}
        text(content, "Offline. Share and Both are unavailable.\nRecord ISO needs no sign-in or pairing.")
    }

    fun cameras(names: List<String>, current: Int, select: (Int) -> Unit) {
        text(content, "Camera", BLUE, 18, true, 18)
        val group = add(content, box(large || names.size > 2), 8)
        val buttons = names.mapIndexed { index, name ->
            button(group, name, gap = if (index == 0) 0 else 8, weight = 1f) { select(index) }
        }
        fun update(selected: Int) {
            buttons.forEachIndexed { index, button ->
                val checked = index == selected
                button.isSelected = checked
                button.text = if (checked) "✓  ${names[index]}" else names[index]
                button.setTextColor(if (checked) INK else WHITE)
                button.background = if (checked) states(BLUE, BLUE, 48) else states(INK, EDGE, 48)
            }
        }
        buttons.forEachIndexed { index, button ->
            button.setOnClickListener {
                if (it.acceptsInput()) {
                    select(index)
                    update(index)
                }
            }
            button.setOnKeyListener { _, key, event ->
                val other = when (key) {
                    KeyEvent.KEYCODE_DPAD_LEFT -> index - 1
                    KeyEvent.KEYCODE_DPAD_RIGHT -> index + 1
                    else -> -1
                }
                if (event.action != KeyEvent.ACTION_DOWN || other !in buttons.indices) false else {
                    buttons[other].requestFocus()
                    buttons[other].performClick()
                    true
                }
            }
        }
        update(current)
    }

    fun mic(checked: Boolean, changed: (Boolean) -> Unit) {
        val toggle = add(content, Switch(host).apply {
            background = states(CARD, EDGE, 14)
            setTextColor(WHITE)
            textSize = 16f
            isChecked = checked
            setPadding(dp(16), dp(12), dp(16), dp(12))
            minHeight = dp(60)
            switchPadding = dp(12)
            thumbTintList = ColorStateList.valueOf(WHITE)
        }, 14)
        val note = text(content, "", gap = 6)
        fun explain(on: Boolean) {
            toggle.text = if (on) "Microphone on" else "Microphone off"
            toggle.trackTintList = ColorStateList.valueOf(if (on) BLUE else 0xff526074.toInt())
            note.text = if (on) "Audio will start with recording, not preview." else "No audio track will be saved."
        }
        explain(checked)
        toggle.setOnCheckedChangeListener { view, on ->
            if (view.acceptsInput()) {
                explain(on)
                changed(on)
            }
        }
    }
}
