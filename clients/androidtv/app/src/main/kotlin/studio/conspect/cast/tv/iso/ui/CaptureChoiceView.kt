package studio.conspect.cast.tv.iso.ui

import android.app.Activity
import android.content.res.ColorStateList
import android.view.View
import android.widget.Switch

/** Review panel, not a launch route. Owner must close on pause, permission prompt, mode,
 * camera or destination change. Submitting reports intent only; never opens a sensor. */
internal class CaptureChoiceView(host: Activity, private val both: Boolean, camera: String,
    destination: String, storage: String, private val reviewed: (CaptureChoice.Selection) -> Unit) {
    private val views = IsoViews(host)
    private val choice = CaptureChoice(both)
    private val switches = mutableListOf<Switch>()
    private val summary: android.widget.TextView
    private var start: android.widget.Button
    private var closed = false

    init {
        require(destination.isNotBlank() && (!both || (camera.isNotBlank() && storage.isNotBlank())))
        with(views) {
            header(if (both) "Camera" else "Share sources")
            val target = card(content)
            text(target, destination, WHITE, 18, true, 0)
            text(target, "Linked · Nothing sent yet")
            if (camera.isNotBlank()) toggle(host, "Share $camera", CaptureChoice.Switch.SHARE_CAMERA)
            else text(content, "Camera unavailable · Microphone only")
            toggle(host, "Share microphone", CaptureChoice.Switch.SHARE_MIC)
            if (both) {
                toggle(host, "Save $camera here", CaptureChoice.Switch.SAVE_CAMERA)
                toggle(host, "Record microphone", CaptureChoice.Switch.RECORD_MIC)
                text(content, "Private file · 720p · 30 fps\n$storage")
            }
            summary = text(content, choice.summary(), BLUE, 16, true)
            summary.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            text(content, "Locking or leaving stops capture.")
            start = primary(if (both) "Start sharing and recording" else "Start sharing", enabled = false) {}
            start.isSaveEnabled = false
        }
    }

    private fun toggle(host: Activity, label: String, field: CaptureChoice.Switch) {
        val control = views.add(views.content, Switch(host).apply {
            isSaveEnabled = false
            background = views.states(0xff181d27.toInt(), 0xff363f4d.toInt(), 14)
            textSize = 16f
            setTextColor(WHITE)
            minHeight = views.dp(56)
            switchPadding = views.dp(12)
            thumbTintList = ColorStateList.valueOf(WHITE)
            setPadding(views.dp(14), views.dp(8), views.dp(14), views.dp(8))
        })
        switches.add(control)
        fun display(on: Boolean) {
            control.text = "$label · ${if (on) "On" else "Off"}"
            control.trackTintList = ColorStateList.valueOf(if (on) BLUE else 0xff526074.toInt())
        }
        display(false)
        control.setOnCheckedChangeListener { _, on ->
            display(on)
            if (!closed) {
                choice.set(field, on)
                refresh()
            }
        }
    }

    private fun refresh() {
        summary.text = choice.summary()
        val displayed = choice.ready()
        val label = when {
            both -> "Start sharing and recording"
            displayed == null -> "Start sharing"
            !displayed.shareCamera -> "Share microphone"
            !displayed.shareMic -> "Share camera"
            else -> "Share camera and microphone"
        }
        // A click already posted by the old button must not apply to different choices.
        start.isEnabled = false
        start.setOnClickListener(null)
        start = views.primary(label, enabled = displayed != null, focus = false) {
            if (displayed != null && start.isShown && start.hasWindowFocus() && choice.submit(displayed) != null) {
                close()
                reviewed(displayed)
            }
        }
        start.isSaveEnabled = false
    }

    fun show() { check(!closed); views.showSetupColumn() }

    fun close() {
        if (closed) return
        closed = true
        choice.close()
        switches.forEach { it.isChecked = false; it.isEnabled = false }
        refresh()
        start.setOnClickListener(null)
    }
}
