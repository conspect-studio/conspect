package studio.conspect.cast.tv.live.ui

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.view.View

/** The mic meter of the live screen (board r4-05): [steps] rounded bars, lit up to [level]; dimmed when not sent. */
internal class MeterView(context: Context, private val steps: Int) : View(context) {
    var level = 0
        set(v) { val c = v.coerceIn(0, steps); if (c != field) { field = c; invalidate() } }
    var dim = false
        set(v) { if (v != field) { field = v; invalidate() } }
    private val on = Paint(Paint.ANTI_ALIAS_FLAG)
    private val off = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = 0xff2a3140.toInt() }
    private val r = RectF()

    init { importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO }

    override fun onDraw(c: Canvas) {
        val gap = height / 6f
        val w = (width - gap * (steps - 1)) / steps
        on.color = if (dim) 0xff5e6a80.toInt() else 0xff4cd68a.toInt()
        for (i in 0 until steps) {
            val x = i * (w + gap)
            r.set(x, height * 0.2f, x + w, height * 0.8f)
            c.drawRoundRect(r, w / 3, w / 3, if (i < level) on else off)
        }
    }
}
