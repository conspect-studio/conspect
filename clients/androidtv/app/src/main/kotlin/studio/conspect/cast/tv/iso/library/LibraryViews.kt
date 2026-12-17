package studio.conspect.cast.tv.iso.library

import android.app.Activity
import android.app.Dialog
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.ColorDrawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.StateListDrawable
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.Window
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import studio.conspect.cast.tv.R.string as S
import kotlin.math.roundToInt

internal val ink = 0xff0b0d11.toInt()
internal val card = 0xff181d27.toInt()
internal val white = 0xffe8ecf1.toInt()
internal val muted = 0xffb4bdca.toInt()
internal val blue = 0xff6aa6ff.toInt()
internal val amber = 0xffffbf51.toInt()
internal val green = 0xff3dd68c.toInt()
internal val red = 0xffff7b7b.toInt()

internal class LibraryViews(private val host: Activity) {
    fun dp(value: Int) = (value * host.resources.displayMetrics.density).roundToInt()
    fun column(padding: Int = 0) = LinearLayout(host).apply {
        orientation = LinearLayout.VERTICAL
        pad(padding)
    }

    fun View.pad(size: Int) = setPadding(dp(size), dp(size), dp(size), dp(size))
    // Only the restoration target may focus in touch mode. Other controls must activate on the first tap.
    fun View.restoreFocus() {
        isFocusableInTouchMode = true
        setOnFocusChangeListener { view, focused ->
            if (!focused) view.isFocusableInTouchMode = false
        }
        requestFocus()
    }
    fun LinearLayout.item(view: View, gap: Int = 12) = addView(view, LinearLayout.LayoutParams(
        MATCH_PARENT, WRAP_CONTENT,
    ).apply { topMargin = dp(gap) })

    fun scroll(content: View) = ScrollView(host).apply {
        addView(content)
        isFocusable = false
    }

    fun text(value: CharSequence, size: Int = 16, color: Int = muted, bold: Boolean = false) = TextView(host).apply {
        text = value
        textSize = size.toFloat()
        setTextColor(color)
        if (bold) setTypeface(typeface, Typeface.BOLD)
        setLineSpacing(0f, 1.12f)
    }

    fun shape(fill: Int, radius: Int = 16, focused: Boolean = false) = GradientDrawable().apply {
        setColor(fill)
        cornerRadius = dp(radius).toFloat()
        if (focused) setStroke(dp(3), Color.WHITE) else setStroke(dp(1), 0xff344051.toInt())
    }

    fun View.control(fill: Int, radius: Int = 36, action: () -> Unit) {
        background = StateListDrawable().apply {
            addState(intArrayOf(android.R.attr.state_focused), shape(fill, radius, true))
            addState(intArrayOf(android.R.attr.state_pressed), shape(fill, radius, true))
            addState(intArrayOf(), shape(fill, radius))
        }
        isFocusable = true
        minimumHeight = dp(56)
        setOnClickListener { action() }
    }

    fun button(label: Int, fill: Int = ink, action: () -> Unit) = Button(host).apply {
        isAllCaps = false
        setText(label)
        textSize = 16f
        setTextColor(if (fill == ink) white else ink)
        setTypeface(typeface, Typeface.BOLD)
        gravity = Gravity.CENTER
        elevation = 0f
        stateListAnimator = null
        control(fill, action = action)
        pad(12)
    }

    fun confirm(title: String, source: View, remove: () -> Unit): Dialog {
        val dialog = Dialog(host)
        dialog.requestWindowFeature(Window.FEATURE_NO_TITLE)
        val cancel = button(S.iso_library_cancel, blue) { dialog.cancel() }
        val delete = button(S.iso_library_permanent, red) {
            dialog.dismiss()
            remove()
        }
        dialog.setContentView(scroll(column(20).apply {
            background = shape(card, 24)
            item(text(host.getString(S.iso_library_confirm, title), 24, white, true), 0)
            item(text(host.getString(S.iso_library_explain), 17))
            item(cancel, 20)
            item(delete)
        }))
        dialog.window?.setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
        dialog.setOnCancelListener { source.restoreFocus() }
        dialog.setOnKeyListener { _, code, event ->
            when (code) {
                KeyEvent.KEYCODE_TAB -> {
                    if (event.action == KeyEvent.ACTION_DOWN) {
                        (if (cancel.hasFocus()) delete else cancel).restoreFocus()
                    }
                    true
                }
                KeyEvent.KEYCODE_ESCAPE -> {
                    if (event.action == KeyEvent.ACTION_UP) dialog.cancel()
                    true
                }
                else -> false
            }
        }
        dialog.show()
        dialog.window?.setLayout(minOf(dp(480), host.resources.displayMetrics.widthPixels - dp(32)), WRAP_CONTENT)
        cancel.restoreFocus()
        return dialog
    }
}
