package studio.conspect.cast.tv.iso.ui

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.view.View
import studio.conspect.cast.tv.iso.IsoCapacity
import kotlin.math.ln
import kotlin.math.ceil

internal fun estimate(bytes: Long?, microphone: Boolean): String {
    if (bytes == null || bytes < 0) return "Time estimate unavailable"
    val minutes = IsoCapacity.secondsLeft(bytes, microphone) / 60
    return when {
        minutes == 0L -> "Under 1 min left"
        minutes < 60 -> "About $minutes min left"
        else -> "About ${minutes / 60} h ${minutes % 60} min left"
    }
}

/** Log-spaced display, not a calibrated full-scale signal. The label gives recorder units. */
internal class PeakBars(context: Context) : View(context) {
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
    private var lit = 0

    init {
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO // adjacent text is the equivalent
        minimumHeight = (resources.displayMetrics.density * 18).toInt()
        visibility = GONE
    }

    fun update(peak: Int?) {
        lit = if (peak == null) 0 else ceil(24 * ln(1.0 + peak) / ln(32769.0)).toInt().coerceIn(0, 24)
        visibility = if (peak == null) GONE else VISIBLE
        invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        val step = width / 24f
        val radius = step * 0.14f
        repeat(24) { i ->
            paint.color = if (i < lit) GREEN else 0xff35404f.toInt()
            canvas.drawRoundRect(step * i, 0f, step * (i + 0.78f), height.toFloat(), radius, radius, paint)
        }
    }
}
