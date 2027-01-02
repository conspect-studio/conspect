package studio.conspect.cast.tv.live

import studio.conspect.cast.tv.live.service.BatteryWarning
import studio.conspect.cast.tv.live.service.LiveIntent
import studio.conspect.cast.tv.live.ui.LivePhase
import studio.conspect.cast.tv.live.ui.ScreenFacts

/** Synthetic layout inputs only; these do not exercise service, transport or notification routes. */
internal fun liveReviewFacts(fontScale: Float): Map<String, ScreenFacts> {
    require(fontScale == 1f || fontScale == 2f)
    val idle = ScreenFacts(
        LivePhase.IDLE, camera = true, micWanted = true, muted = false,
        inCall = false, iso = false, returnOn = false, readiness = emptyList(),
        fontScale = fontScale,
    )
    val live = idle.copy(phase = LivePhase.SENDING, sinceMs = 1_000, nowMs = 13_000)
    return linkedMapOf(
        "iso-only-muted" to live.copy(muted = true, iso = true, isoWanted = true),
        "battery" to live.copy(batteryWarning = BatteryWarning.screenText(10)),
        "sound-lost" to live.copy(micStopped = "no sound from the microphone"),
        "sign-in-needed" to live.copy(phase = LivePhase.NOT_SENDING, signInNeeded = true),
        "retry-stall" to live.copy(phase = LivePhase.NOT_SENDING, isoWanted = true),
        "interrupted-preview" to idle.copy(interruptionPreview = true),
        "studio-identity" to live,
        "iso-storage-failure" to live.copy(isoProblem = "Not enough free space for the ISO"),
    )
}

/** Distinct engine and source IDs ensure the incoming screen cannot stand in for the active broadcast. */
internal object LiveReviewStudioIdentity {
    const val incomingEngine = "review-incoming-engine"
    const val incomingSource = "review-incoming-source"
    const val incomingName = "Incoming Studio"
    const val activeName = "On-Air Studio"
    val active = LiveIntent(
        engineId = "review-active-engine", objectId = "review-active-source",
        camera = true, mic = true, iso = false, returnOn = false,
        startedAtMs = 1_000, destination = activeName, sent = true,
    )
}
