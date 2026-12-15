package studio.conspect.cast.tv

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ColorFilter
import android.graphics.Matrix
import android.graphics.Paint
import android.graphics.PixelFormat
import android.graphics.RadialGradient
import android.graphics.Rect
import android.graphics.Shader
import android.graphics.Typeface
import android.graphics.drawable.Drawable
import android.text.SpannableStringBuilder
import android.text.Spanned
import android.text.style.ForegroundColorSpan
import android.text.style.ImageSpan
import android.text.style.StyleSpan
import android.view.LayoutInflater
import android.view.View
import android.widget.TextView
import kotlin.math.roundToInt

/** The idle screen (#844): how to cast from a browser to this TV. Static; it reports no readiness or state. */
object IdleScreen {
    private const val LABEL_COLOUR = 0xFFE8ECF1.toInt()
    private const val GLYPH_SCALE = 0.95f
    private const val NBSP = "\u00a0"

    fun create(context: Context): View {
        val screen = LayoutInflater.from(context).inflate(R.layout.idle_screen, null)
        screen.background = Glow()

        val step2 = screen.findViewById<TextView>(R.id.idle_step_2)
        step2.text = sentence(context, R.string.idle_step_2, castButton(context, step2.textSize))
        screen.findViewById<TextView>(R.id.idle_step_3).text =
            sentence(context, R.string.idle_step_3, label(context.getString(R.string.idle_choose_tv_button)))
        screen.findViewById<TextView>(R.id.idle_version).text =
            context.getString(R.string.idle_version, BuildConfig.VERSION_NAME)
        return screen
    }

    /** A sender control's name: bright and bold, plain text rather than something that looks like a button. */
    private fun label(name: CharSequence) = SpannableStringBuilder(name).apply {
        setSpan(StyleSpan(Typeface.BOLD), 0, length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
        setSpan(ForegroundColorSpan(LABEL_COLOUR), 0, length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
    }

    /**
     * Glyph + "Cast", joined by no-break spaces so they stay together. The glyph replaces the first of them,
     * so a screen reader hears only "Cast". It is sized from the text, so it follows the font scale.
     */
    private fun castButton(context: Context, textSize: Float): CharSequence {
        val glyph = checkNotNull(context.getDrawable(R.drawable.ic_cast_inline))
        val side = (textSize * GLYPH_SCALE).roundToInt()
        glyph.setBounds(0, 0, side, side)
        return SpannableStringBuilder(NBSP + NBSP).apply {
            setSpan(ImageSpan(glyph, ImageSpan.ALIGN_BASELINE), 0, 1, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
            append(label(context.getString(R.string.idle_cast_button)))
        }
    }

    /** The string resource with its single `%1$s` replaced by [part], keeping the part's spans. */
    private fun sentence(context: Context, id: Int, part: CharSequence): CharSequence {
        val (before, after) = context.getString(id).split("%1\$s", limit = 2)
        return SpannableStringBuilder(before).append(part).append(after)
    }

    /**
     * Elliptical radial background, proportional to the bounds (centre 960,410 and radii 842x587 at 1080p).
     * A vector gradient would need API 24; minSdk is 23.
     */
    private class Glow : Drawable() {
        private val paint = Paint(Paint.DITHER_FLAG)

        override fun onBoundsChange(bounds: Rect) {
            if (bounds.isEmpty) return
            val x = bounds.exactCenterX()
            val y = bounds.top + bounds.height() * 410f / 1080f
            val radiusX = bounds.width() * 842f / 1920f
            val radiusY = bounds.height() * 587f / 1080f
            paint.shader = RadialGradient(
                x, y, radiusX, Color.rgb(0x15, 0x1b, 0x26), Color.rgb(0x0a, 0x0c, 0x0f), Shader.TileMode.CLAMP,
            ).apply { setLocalMatrix(Matrix().apply { setScale(1f, radiusY / radiusX, x, y) }) }
        }

        override fun draw(canvas: Canvas) = canvas.drawRect(bounds, paint)

        override fun setAlpha(alpha: Int) {
            paint.alpha = alpha
        }

        override fun setColorFilter(colorFilter: ColorFilter?) {
            paint.colorFilter = colorFilter
        }

        @Deprecated("Deprecated in Java")
        override fun getOpacity(): Int = PixelFormat.OPAQUE
    }
}
