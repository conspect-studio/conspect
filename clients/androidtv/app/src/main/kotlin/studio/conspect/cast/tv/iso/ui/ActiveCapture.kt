package studio.conspect.cast.tv.iso.ui

import studio.conspect.cast.tv.iso.BothControls
import studio.conspect.cast.tv.iso.IsoOutcome
import studio.conspect.cast.tv.iso.IsoState

/** Main-thread, one submitted Both take, local sinks only. Selected sources are not
 * receiver evidence. No network, restart, or positive delivery state exists here. */
internal class ActiveCapture(private val choice: CaptureChoice.Selection, private val destination: String,
    private val controls: BothControls) {
    init { require(choice.shareCamera && choice.saveCamera && destination.isNotBlank()) }

    enum class Stop { VIDEO, MIC, SHARING, RECORDING, ALL }
    class Display internal constructor(val file: String, val destination: String, val sources: String,
        val recordPeak: Int?, val localPeak: Int?, val stops: Set<Stop>, internal val binding: Any)

    private val video get() = controls.videoRequested
    private val mic get() = choice.shareMic && controls.micRequested
    private var saving = false
    private var stopping = false
    private var terminal: Display? = null
    private var current: Display? = null

    fun update(state: IsoState, recordPeak: Int? = null, localPeak: Int? = null): Display {
        terminal?.let { return it }
        if (!state.busy || !state.active || state.stopping) stopping = true
        val recording = state.recording && state.outcome == null && !saving && !stopping
        val file = when (state.outcome) {
            IsoOutcome.SAVED -> if (!state.clipId.isNullOrBlank()) "Saved locally" else "Checking private file…"
            IsoOutcome.FAILED -> "Recording failed"
            IsoOutcome.INTERRUPTED -> state.message
            IsoOutcome.CANCELLED -> "Cancelled"
            null -> when {
                recording -> "Recording"
                stopping -> "Stopping…"
                saving || state.startedAtMillis != null -> "Saving private file…"
                else -> "Starting…"
            }
        }
        val sources = when {
            !state.busy || (!video && !mic) -> "Sharing stopped"
            stopping -> "Stopping sources…"
            video && mic -> "Local only · Camera + mic"
            mic -> "Local only · Mic only"
            else -> "Local only · Camera only"
        }
        val stops = buildSet {
            if (!stopping) {
                if (recording) add(Stop.RECORDING)
                if (video) add(Stop.VIDEO)
                if (mic) add(Stop.MIC)
                if (video || mic) add(Stop.SHARING)
                if (video || mic || !recording) add(Stop.ALL)
            }
        }
        // Refreshing meters must not cancel a key press. Changing the meaning of
        // any button must retire queued actions, even if the same label returns.
        val binding = current?.takeIf { it.stops == stops && it.file == file && it.sources == sources }?.binding ?: Any()
        val next = Display(file, destination, sources, recordPeak.takeIf { recording && choice.recordMic },
            localPeak.takeIf { !stopping && mic }, stops, binding)
        current = next
        if (!state.busy) terminal = next
        return next
    }

    fun press(display: Display, stop: Stop): Boolean {
        val shown = current ?: return false
        if (shown.binding !== display.binding || stop !in shown.stops) return false
        // The owner can withdraw either source between a render and a queued click.
        if ((Stop.VIDEO in shown.stops) != video || (Stop.MIC in shown.stops) != mic) return false
        current = null // Callbacks can synchronously publish a new controller state.
        when (stop) {
            Stop.VIDEO -> controls.stopVideo()
            Stop.MIC -> controls.stopMic()
            Stop.SHARING -> controls.stopSharing()
            Stop.ALL -> { stopping = true; controls.stopAll() }
            Stop.RECORDING -> {
                if (!controls.stopRecording()) return false
                saving = true
            }
        }
        return true
    }
}
