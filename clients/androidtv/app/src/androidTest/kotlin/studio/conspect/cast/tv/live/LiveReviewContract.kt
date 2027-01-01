package studio.conspect.cast.tv.live

import studio.conspect.cast.tv.live.ui.LivePhase
import studio.conspect.cast.tv.live.ui.LiveScreenModel
import studio.conspect.cast.tv.live.ui.ScreenFacts
import studio.conspect.cast.tv.live.ui.Slot
import studio.conspect.cast.tv.live.ui.liveStudioLabel
import studio.conspect.cast.tv.live.ui.otherLiveBroadcast

/** Fail before capture if the fixture no longer exercises the intended production state. */
internal fun verifyLiveReviewState(name: String, facts: ScreenFacts) {
    val screen = LiveScreenModel.screen(facts)
    check(screen.meterInRow == (facts.fontScale == 1f))
    fun hasStop(slot: Slot) = screen.buttons.any { it.slot == slot && it.enabled && it.hold }
    if (name != "interrupted-preview") check(hasStop(Slot.STOP_LIVE))
    if (facts.phase != LivePhase.IDLE && !facts.isoWanted) {
        val iso = screen.buttons.single { it.slot == Slot.RECORD_ISO }
        check(!iso.enabled && iso.label == "ISO off")
    }
    when (name) {
        "iso-only-muted" -> {
            check(screen.micLabel == "ISO only" && hasStop(Slot.STOP_ISO))
            check(screen.banner == "Muted for live · still recording to ISO")
        }
        "battery" -> check(screen.banner != null && screen.banner == facts.batteryWarning)
        "sound-lost" -> {
            check(!facts.muted && screen.chip.text == "Sending camera · mic stopped")
            check(screen.banner == "Mic stopped: no sound from the microphone")
        }
        "sign-in-needed" -> check(screen.chip.text == "Sign in to resume live")
        "retry-stall" -> {
            check(screen.chip.text == "Not sending · still trying" && hasStop(Slot.STOP_ISO))
            check(screen.banner == "ISO recording not confirmed")
        }
        "interrupted-preview" -> {
            check(screen.noPicture == "Camera preview is off after interruption")
            check(screen.buttons.any { it.slot == Slot.GO_LIVE && it.enabled && !it.hold })
            val iso = screen.buttons.single { it.slot == Slot.RECORD_ISO }
            check(!iso.enabled && iso.label == "ISO off" && iso.spokenLabel == "ISO off · requires the camera")
        }
        "studio-identity" -> with(LiveReviewStudioIdentity) {
            val other = otherLiveBroadcast(active, incomingEngine, incomingSource)
            check(liveStudioLabel(other, incomingName) == activeName)
        }
        "iso-storage-failure" -> check(screen.banner == "ISO not recording · not enough free space")
        else -> error("Unknown Live review case: $name")
    }
}
