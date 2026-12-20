package studio.conspect.cast.tv.iso.ui

import android.app.Activity
import android.os.SystemClock
import android.text.format.Formatter
import android.view.View
import android.widget.Button
import android.widget.LinearLayout
import studio.conspect.cast.tv.iso.IsoCapacity
import studio.conspect.cast.tv.iso.IsoController
import studio.conspect.cast.tv.iso.IsoOutcome
import studio.conspect.cast.tv.iso.IsoState
import studio.conspect.cast.tv.iso.SecondaryAudio
import studio.conspect.cast.tv.iso.ui.ActiveCapture.Stop
import java.util.Locale

/** Local test sinks only. The owner observes this take, handles foreground loss and
 * closes the panel on disposal. No activity route, receiver state or start action. */
internal class ActiveCaptureView(private val host: Activity, private val model: ActiveCapture,
    private val controller: IsoController, private val audio: SecondaryAudio,
    private val recordMic: Boolean, camera: String) {
    private val views = IsoViews(host)
    private val status = views.pinnedStatus()
    private val file = views.text(status, "", RED, 18, true, 0)
    private val clock = views.text(status, "", WHITE, 21, true, 0).apply { fontFeatureSettings = "tnum" }
    private val tracks = views.text(status, "", AMBER, 16, true, 4)
    private val destination = views.text(status, "", WHITE, 16, true, 2)
    private val recording = views.card(views.content)
    init { views.text(recording, "$camera · 720p · 30 fps", WHITE, 16, true, 0) }
    private val storage = views.text(recording, "")
    private val recordLevel = views.text(recording, "")
    private val recordBars = views.add(recording, PeakBars(host), 4)
    private val sources = views.card(views.content)
    private val localLevel = views.text(sources, "", gap = 0)
    private val localBars = views.add(sources, PeakBars(host), 4)
    private val buttons = mutableListOf<Button>()
    private var closed = false
    private var binding: Any? = null
    lateinit var display: ActiveCapture.Display
        private set

    init {
        file.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        tracks.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        views.text(views.content, "Locking or leaving stops capture.")
        views.showSetupColumn()
    }

    private val tick = Runnable { render(controller.state) }

    fun render(state: IsoState) {
        if (closed) return
        status.removeCallbacks(tick)
        display = model.update(state, controller.latestPeak(), audio.livePeak())
        if (binding !== display.binding) {
            binding = display.binding
            bind(display, state)
        }
        val capturing = Stop.RECORDING in display.stops
        if (capturing) {
            val seconds = ((SystemClock.elapsedRealtime() - (state.startedAtMillis ?: SystemClock.elapsedRealtime()))
                .coerceAtLeast(0L)) / 1000
            clock.text = String.format(Locale.ROOT, "%02d:%02d:%02d", seconds / 3600, seconds / 60 % 60, seconds % 60)
            val space = controller.freshStorage()
            val low = space != null && IsoCapacity.secondsLeft(space.budgetBytes, recordMic) < 60
            storage.setTextColor(if (low) AMBER else WHITE)
            storage.text = if (space == null) "Storage estimate unavailable" else
                "${Formatter.formatFileSize(host, space.freeBytes)} free · ${estimate(space.budgetBytes, recordMic)}"
            recordLevel.text = if (recordMic) level("Recording mic", display.recordPeak) else "Recording mic off · Silent file"
        }
        recordBars.update(display.recordPeak)
        localLevel.text = level("Local mic level", display.localPeak)
        localBars.update(display.localPeak)
        if (state.busy && state.active && display.stops.isNotEmpty()) status.postDelayed(tick, 250)
    }

    private fun level(label: String, peak: Int?) = "$label · " + (peak?.let { "Relative peak $it" } ?: "Unavailable")

    private fun bind(snapshot: ActiveCapture.Display, state: IsoState) {
        val focus = buttons.firstOrNull { it.hasFocus() }?.text
        val initial = buttons.isEmpty()
        retireButtons()
        file.text = snapshot.file
        tracks.text = snapshot.sources
        destination.text = snapshot.destination
        val stops = snapshot.stops
        val capturing = Stop.RECORDING in stops
        file.setTextColor(when {
            capturing -> RED
            state.outcome == IsoOutcome.FAILED || state.outcome == IsoOutcome.INTERRUPTED -> AMBER
            else -> BLUE
        })
        clock.visibility = if (capturing) View.VISIBLE else View.GONE
        recording.visibility = clock.visibility
        sources.visibility = if (Stop.SHARING in stops) View.VISIBLE else View.GONE
        localLevel.visibility = if (Stop.MIC in stops) View.VISIBLE else View.GONE
        fun press(stop: Stop) {
            if (closed || !status.isShown || !status.hasWindowFocus() || binding !== snapshot.binding) return
            model.press(snapshot, stop)
            render(controller.state)
        }
        fun secondary(parent: LinearLayout, stop: Stop, label: String) {
            if (stop in stops) buttons.add(views.button(parent, label) { press(stop) })
        }
        val primary = if (Stop.ALL in stops) Stop.ALL else Stop.RECORDING
        if (primary != Stop.RECORDING) secondary(recording, Stop.RECORDING, "Stop recording and save")
        secondary(sources, Stop.VIDEO, "Stop live video")
        secondary(sources, Stop.MIC, "Stop live mic")
        secondary(sources, Stop.SHARING, "Stop sharing")
        if (primary in stops) {
            val label = if (primary == Stop.ALL) "Stop all" else "Stop recording and save"
            val pinned = views.primary(label, color = RED, focus = initial) { press(primary) }
            buttons.add(pinned)
            if (focus != null) (buttons.firstOrNull { it.text == focus } ?: pinned).requestFocus()
        }
    }

    private fun retireButtons() {
        for (button in buttons) {
            button.isEnabled = false
            button.setOnClickListener(null)
            (button.parent as? LinearLayout)?.removeView(button)
        }
        buttons.clear()
    }

    fun close() {
        closed = true
        status.removeCallbacks(tick)
        retireButtons()
    }
}
