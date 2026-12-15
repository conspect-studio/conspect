package studio.conspect.cast.tv

import android.app.Activity
import android.app.Dialog
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.LayerDrawable
import android.graphics.drawable.StateListDrawable
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.Window
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView

/** One selectable row of the track menu. */
class TrackRow(val label: String, val selected: Boolean, val onChoose: () -> Unit)

/**
 * Remote-driven track menu (#849): labeled Audio / Subtitles groups, one blue focus ring,
 * and a green selected state (accent bar, filled radio, SELECTED label). The dialog stays open
 * after a choice and the selection mark moves to the chosen row so the result is visible.
 */
object TrackMenuDialog {
    private const val GREEN = "#42d6a0"
    private const val FOCUS_BLUE = "#8ec1ff"

    fun show(activity: Activity, audio: List<TrackRow>, subtitles: List<TrackRow>): Dialog {
        val d = activity.resources.displayMetrics.density
        fun dp(v: Int) = (v * d).toInt()
        val dialog = Dialog(activity)
        dialog.requestWindowFeature(Window.FEATURE_NO_TITLE)
        val column = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(40), dp(32), dp(40), dp(24))
            background = GradientDrawable().apply {
                setColor(Color.parseColor("#151b27")); cornerRadius = dp(16).toFloat()
                setStroke(dp(2), Color.parseColor("#344052"))
            }
        }
        fun text(s: String, size: Float, color: String, bold: Boolean = false) = TextView(activity).apply {
            this.text = s; textSize = size; setTextColor(Color.parseColor(color))
            if (bold) setTypeface(typeface, Typeface.BOLD)
        }
        column.addView(text("Playback settings", 30f, "#f4f7fb", true))
        column.addView(text("Choose the audio and subtitle tracks for this program.", 16f, "#aeb9c9"))

        var first: View? = null
        var focusTarget: View? = null

        fun section(title: String, rows: List<TrackRow>) {
            if (rows.isEmpty()) return
            column.addView(text(title.uppercase(), 15f, "#88b9ff", true).apply {
                letterSpacing = 0.12f; setPadding(0, dp(20), 0, dp(8))
            })
            val marks = ArrayList<TextView>()
            val radios = ArrayList<TextView>()
            val views = ArrayList<LinearLayout>()
            fun paint(selectedIdx: Int) {
                views.forEachIndexed { i, v ->
                    val sel = i == selectedIdx
                    radios[i].text = if (sel) "\u25C9" else "\u25CB"
                    radios[i].setTextColor(Color.parseColor(if (sel) GREEN else "#e9edf4"))
                    marks[i].visibility = if (sel) View.VISIBLE else View.INVISIBLE
                    v.contentDescription = rows[i].label + if (sel) ", selected" else ""
                    val base = GradientDrawable().apply { setColor(Color.parseColor("#17202e")); cornerRadius = dp(10).toFloat() }
                    val bar = GradientDrawable().apply {
                        setColor(if (sel) Color.parseColor(GREEN) else Color.TRANSPARENT); cornerRadius = dp(3).toFloat()
                    }
                    val resting = LayerDrawable(arrayOf(base, bar)).apply { setLayerInset(1, dp(6), dp(8), 0, dp(8)); setLayerWidth(1, dp(6)); setLayerGravity(1, Gravity.START) }
                    val focused = LayerDrawable(arrayOf(
                        GradientDrawable().apply {
                            setColor(Color.parseColor("#1d2b42")); setStroke(dp(4), Color.parseColor(FOCUS_BLUE)); cornerRadius = dp(10).toFloat()
                        },
                        bar,
                    )).apply { setLayerInset(1, dp(10), dp(10), 0, dp(10)); setLayerWidth(1, dp(6)); setLayerGravity(1, Gravity.START) }
                    v.background = StateListDrawable().apply {
                        addState(intArrayOf(android.R.attr.state_focused), focused)
                        addState(intArrayOf(), resting)
                    }
                }
            }
            rows.forEachIndexed { i, r ->
                val radio = text(if (r.selected) "\u25C9" else "\u25CB", 24f, "#e9edf4")
                val label = text(r.label, 22f, "#e9edf4").apply { setPadding(dp(14), 0, dp(8), 0) }
                val mark = text("SELECTED", 16f, "#72e0b5", true)
                val row = LinearLayout(activity).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    minimumHeight = dp(56)
                    setPadding(dp(24), dp(8), dp(20), dp(8))
                    isFocusable = true
                    isClickable = true
                    addView(radio)
                    addView(label, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
                    addView(mark)
                }
                radios += radio; marks += mark; views += row
                column.addView(row, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply { bottomMargin = dp(6) })
                row.setOnClickListener { r.onChoose(); paint(i) }
                if (first == null) first = row
                if (r.selected && focusTarget == null) focusTarget = row
            }
            paint(rows.indexOfFirst { it.selected })
        }
        section("Audio", audio)
        section("Subtitles", subtitles)
        column.addView(text("\u2191\u2193 Move     OK Select     BACK Close", 16f, "#f4f7fb", true).apply { setPadding(0, dp(18), 0, 0) })
        dialog.setContentView(ScrollView(activity).apply { addView(column) })
        dialog.window?.setBackgroundDrawable(GradientDrawable().apply { setColor(Color.TRANSPARENT) })
        dialog.window?.setLayout(dp(640), ViewGroup.LayoutParams.WRAP_CONTENT)
        dialog.show()
        (focusTarget ?: first)?.requestFocus()
        return dialog
    }
}
