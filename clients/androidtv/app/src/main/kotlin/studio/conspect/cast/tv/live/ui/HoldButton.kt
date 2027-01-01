package studio.conspect.cast.tv.live.ui

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.RectF
import android.os.SystemClock
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.accessibility.AccessibilityNodeInfo

/**
 * Hold-to-stop (board r4-05): a ring fills over [HOLD_MS] while pressed; releasing early cancels. Keyboard, D-pad
 * and switch access hold the key the same way. TalkBack's double-tap cannot hold, so its click opens a confirm
 * instead ([onAccessibleClick]); nothing stops on a single plain tap.
 */
internal class HoldButton(context: Context, private val ringColor: Int, private val onHeld: () -> Unit,
    private val onAccessibleClick: () -> Unit) : View(context) {
    companion object { const val HOLD_MS = 1_200L }

    private var downAt = 0L
    val holding: Boolean get() = downAt != 0L
    /** A landscape reflow can wait until this gesture completes or is cancelled. */
    var afterHold: (() -> Unit)? = null
    private val ring = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.STROKE; color = ringColor }
    private val track = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.STROKE; color = 0x55ffffff }
    private val square = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = 0xffedf1f7.toInt() }
    private val box = RectF()
    var glyph: Glyph = Glyph.STOP_LIVE

    enum class Glyph { STOP_LIVE, STOP_ISO }

    init {
        isFocusable = true
        isClickable = true
    }

    /** TalkBack / Switch Access "click": cannot hold, so it asks for a confirm. A touch never takes this path. */
    override fun performAccessibilityAction(action: Int, arguments: android.os.Bundle?): Boolean {
        if (action == AccessibilityNodeInfo.ACTION_CLICK && isEnabled) { onAccessibleClick(); return true }
        return super.performAccessibilityAction(action, arguments)
    }

    private val tick = object : Runnable {
        override fun run() {
            if (downAt == 0L) return
            if (SystemClock.uptimeMillis() - downAt >= HOLD_MS) { cancelHold(); onHeld(); return }
            invalidate(); postOnAnimation(this)
        }
    }

    private fun press() { cancelHold(); downAt = SystemClock.uptimeMillis(); postOnAnimation(tick) }

    fun cancelHold() {
        downAt = 0
        removeCallbacks(tick)
        invalidate()
        afterHold?.also { afterHold = null; it() }
    }

    override fun onDetachedFromWindow() {
        cancelHold()
        super.onDetachedFromWindow()
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        if (!hasWindowFocus) cancelHold()
    }

    override fun onFocusChanged(gainFocus: Boolean, direction: Int, previouslyFocusedRect: Rect?) {
        super.onFocusChanged(gainFocus, direction, previouslyFocusedRect)
        if (!gainFocus) cancelHold()
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(e: MotionEvent): Boolean {
        if (!isEnabled) return false
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> { press(); parent?.requestDisallowInterceptTouchEvent(true) }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> cancelHold()
        }
        return true
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if ((keyCode == KeyEvent.KEYCODE_DPAD_CENTER || keyCode == KeyEvent.KEYCODE_ENTER || keyCode == KeyEvent.KEYCODE_SPACE) &&
            event.repeatCount == 0) { press(); return true }
        return super.onKeyDown(keyCode, event)
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        if (keyCode == KeyEvent.KEYCODE_DPAD_CENTER || keyCode == KeyEvent.KEYCODE_ENTER || keyCode == KeyEvent.KEYCODE_SPACE) {
            cancelHold(); return true
        }
        return super.onKeyUp(keyCode, event)
    }

    override fun onInitializeAccessibilityNodeInfo(info: AccessibilityNodeInfo) {
        super.onInitializeAccessibilityNodeInfo(info)
        info.className = android.widget.Button::class.java.name
    }

    override fun onDraw(c: Canvas) {
        val s = minOf(width, height).toFloat()
        val stroke = s * 0.06f
        ring.strokeWidth = stroke; track.strokeWidth = stroke
        box.set(stroke, stroke, s - stroke, s - stroke)
        box.offset((width - s) / 2, (height - s) / 2)
        c.drawOval(box, track)
        if (downAt != 0L) {
            val p = ((SystemClock.uptimeMillis() - downAt).toFloat() / HOLD_MS).coerceIn(0f, 1f)
            c.drawArc(box, -90f, 360f * p, false, ring)
        }
        val cx = width / 2f; val cy = height / 2f
        val h = s * if (glyph == Glyph.STOP_LIVE) 0.18f else 0.11f
        c.drawRoundRect(cx - h, cy - h, cx + h, cy + h, h * 0.2f, h * 0.2f, square)
        // Stop ISO: a ring around the square, so the two stops differ by shape, not by colour alone.
        if (glyph == Glyph.STOP_ISO) {
            val r = s * 0.22f
            square.style = Paint.Style.STROKE; square.strokeWidth = stroke * 0.6f
            c.drawCircle(cx, cy, r, square)
            square.style = Paint.Style.FILL
        }
    }
}
