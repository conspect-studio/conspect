package studio.conspect.cast.tv.live.ui

import studio.conspect.cast.tv.live.service.CheckRow
import studio.conspect.cast.tv.live.service.CheckState

/**
 * What the live screen shows (boards r4-05, r4-27, round 4 with the lead's changes), pure so every rule is tested:
 * - Go live is always one tap. Readiness is a chip ("3 to check") on the preview, never a sheet after the tap.
 * - Only "Sending" is a filled chip. Connecting, Not live and Not sending are outlined.
 * - MIC MUTED and MIC IN CALL use the same amber pill; the picture is still sent.
 * - Stop live and Stop ISO are two separate hold-to-stop slots with different glyphs.
 * - Ended by the operator or taken over: show the reason without promising a restart.
 */
internal enum class ChipStyle { FILLED, OUTLINED, WARNING }

internal enum class LivePhase { IDLE, CONNECTING, SENDING, NOT_SENDING }

/** Why live ended without the user (shown on the preview with the same one-tap Go live). */
internal enum class EndReason { OPERATOR, TAKEN_OVER, BATTERY }

internal data class ScreenFacts(
    val phase: LivePhase,
    val camera: Boolean,
    val micWanted: Boolean,
    val muted: Boolean,
    val inCall: Boolean,
    val iso: Boolean,
    val returnOn: Boolean,
    val readiness: List<CheckRow>,
    val ended: EndReason? = null,
    /** Text scale (Configuration.fontScale). At 1.75+ the meter folds into the mic button. */
    val fontScale: Float = 1f,
    /** Why the camera cannot show or send, in plain words (permission off, in use), or null. */
    val cameraProblem: String? = null,
    /** The live leg's round trip, ms, while sending. */
    val rttMs: Long? = null,
    /** Since when the broadcast runs (elapsed ms) and now, for the REC timer. */
    val sinceMs: Long? = null,
    val nowMs: Long = 0,
    /** The engine's tally wire value (on_programme, on_preview, not_used, unknown). */
    val tally: String = "unknown",
    /**
     * While sending: why the camera / the mic stopped reaching the connection (nothing new handed over for 2 s), or
     * null while it flows. The chip follows what is really sent (lead, run 51890651300).
     */
    val cameraStopped: String? = null,
    val micStopped: String? = null,
    /** This broadcast has a return to play (the rig has a return output); null before live (not known yet). */
    val returnAvailable: Boolean? = null,
    /**
     * The phone cannot encode even the lowest size at the full rate (#1156: the rate is never lowered). Sending goes
     * on at the full rate; some frames are dropped, and the screen says so.
     */
    val overloaded: Boolean = false,
    /** Low battery while live ([BatteryWarning.screenText]): a banner above the buttons, never covering Stop. */
    val batteryWarning: String? = null,
    /** The studio refused the picture or the sound ([studio.conspect.cast.tv.live.session.RefusalWords.line]). */
    val refusal: String? = null,
    /** Sending held for a person ([studio.conspect.cast.tv.live.session.PersonWords]). */
    val personHold: studio.conspect.cast.tv.live.session.PersonReason? = null,
    /** Another device holds the source; this one keeps trying. */
    val otherDevice: Boolean = false,
    val signInNeeded: Boolean = false,
    /** The device's cameras: with one, no Switch is offered (lead, #1070). */
    val cameraCount: Int = 2,
    val micAvailable: Boolean = true,
    /** A camera switch is under way: the button waits and says so (lead: five fast taps end on one camera). */
    val switching: Boolean = false,
    /** The last switch fell back ([studio.conspect.cast.tv.live.service.CameraSwitch.couldNotStart]). */
    val switchNotice: String? = null,
    /** The camera delivers fewer frames than the rate ([studio.conspect.cast.tv.live.service.CameraChoice.lowLight]). */
    val lowLight: String? = null,
    /** A terminal failed ISO start, distinct from camera or live-publish failures. */
    val isoProblem: String? = null,
    /** The running service still owns an ISO take, including while opening, retrying, or stalled. */
    val isoWanted: Boolean = iso,
    val interruptionPreview: Boolean = false,
    /** Pre-live selection only: no take exists yet, and Go live must remain available. */
    val recordIsoOnStart: Boolean = false,
)

/** Board r4-04/r4-05 icons; each is a drawn vector (res/drawable), never a font glyph or emoji. */
internal enum class Icon { MINUS_CIRCLE, SPINNER, ARROW_UP, WARNING, HELP, MIC, MIC_OFF, HEADPHONES, SWITCH, RECORD, STOP,
    CHECK, SIGNAL, CAMERA_OFF, REC_DOT }

/** The info row under the picture: the mic on the left; readiness before going live, the link quality while live. */
internal data class InfoRow(val micLabel: String, val micIcon: Icon, val meterDim: Boolean, val isoOnly: Boolean,
    val right: String?, val rightIcon: Icon?, val rightWarn: Boolean)

internal data class Chip(val text: String, val style: ChipStyle, val pill: String? = null, val icon: Icon? = null)

internal enum class Slot { RECORD_ISO, STOP_ISO, MIC, GO_LIVE, STOP_LIVE, RETURN, SWITCH }

internal data class Button(val slot: Slot, val label: String, val enabled: Boolean = true, val hold: Boolean = false,
    val amber: Boolean = false, val icon: Icon? = null, val active: Boolean = false, val primary: Boolean = false,
    val spokenLabel: String = label)

internal data class Screen(
    val chip: Chip,
    /** "3 to check", or null when nothing is left to check. Never shown while live. */
    val readinessChip: String?,
    val banner: String?,
    val buttons: List<Button>,
    val meterInRow: Boolean,
    val micLabel: String,
    val info: InfoRow? = null,
    /** "Tally unknown" etc. with its icon. */
    val tally: Chip? = null,
    /** "REC 00:04:12" while the ISO records, or null. */
    val rec: String? = null,
    /** The picture panel when there is no picture: icon and the reason (never an empty frame without one). */
    val noPicture: String? = null,
    /** The readiness chip's own words: the single item, or "N to check" (both open the list in one tap). */
    val readinessTitle: String? = null,
    /**
     * What a dismissal of [banner] is keyed on (lead, on 902ba909): the KIND for a note whose numbers drift (a slow
     * camera's fps), so the cross holds until that state ends and starts again; the band for the battery (15, 10, 5,
     * 1 %: each band shows again); the whole words for everything else (a refusal of another part shows again).
     */
    val bannerKey: String? = null,
)

internal object LiveScreenModel {
    /** The warning band of a battery line: the lowest of 15, 10, 5, 1 at or above its percent. */
    fun batteryBand(line: String): Int? = Regex("""Battery (\d+) %""").find(line)?.groupValues?.get(1)?.toIntOrNull()
        ?.let { pct -> listOf(1, 5, 10, 15).firstOrNull { pct <= it } }

    /**
     * The banner after the person's cross (pure): hidden while [shownKey] equals [dismissedKey]. A key that went
     * away (the state ended) clears the dismissal, so the same kind starting again shows again.
     */
    data class Dismissal(val key: String?) {
        fun next(shownKey: String?): Dismissal = if (shownKey != key) Dismissal(null) else this
        fun hides(shownKey: String?): Boolean = shownKey != null && shownKey == key
    }

    /** #1156: the full frame rate is kept; this phone drops frames even at the lowest size. */
    /** The Switch button's own reason when it is off (its label: a disabled control says why). */
    const val NOT_DURING_ISO = "Switch after ISO"
    const val ONE_CAMERA = "One camera"
    const val SWITCHING = "Switching"
    const val OVERLOADED = "Phone too slow · smallest picture, full rate, some frames dropped"
    /**
     * The dismissible note about the past. "While you were away" belongs to the running broadcast; the last
     * broadcast's outcome only to the idle preview, never next to Connecting/Sending (run 51873903508).
     */
    fun pastNote(away: String?, outcome: String?, phase: LivePhase): String? =
        away ?: outcome.takeIf { phase == LivePhase.IDLE }

    const val FOLD_SCALE = 1.75f

    fun toCheck(rows: List<CheckRow>) = rows.count { it.state != CheckState.OK }

    fun screen(facts: ScreenFacts): Screen {
        // One camera state (lead, run 51904479070, font 2.0): while sending, pictures going out IS the camera's state;
        // a stale failure must not put "Camera could not start" over the live picture or disable ISO and Switch.
        val f = if (facts.phase == LivePhase.SENDING && facts.camera && facts.cameraStopped == null && facts.cameraProblem != null &&
            facts.cameraProblem != "Camera permission off") facts.copy(cameraProblem = null) else facts
        // In ISO-only mode the service mute applies to live, not the microphone track in the local take.
        val micMuted = f.muted && (f.phase != LivePhase.IDLE || !f.isoWanted)
        val micPill = when {
            f.phase != LivePhase.SENDING && f.phase != LivePhase.NOT_SENDING -> null
            f.inCall -> "MIC IN CALL"
            f.micWanted && micMuted -> "MIC MUTED"
            else -> null
        }
        val micOnAir = f.micWanted && micPill == null
        val chip = if (f.signInNeeded && f.phase != LivePhase.IDLE) {
            Chip("Sign in to resume live", ChipStyle.WARNING, micPill, Icon.WARNING)
        } else when (f.phase) {
            LivePhase.IDLE -> Chip("Not live · nothing sent", ChipStyle.OUTLINED, icon = Icon.MINUS_CIRCLE)
            LivePhase.CONNECTING -> Chip("Connecting…", ChipStyle.OUTLINED, icon = Icon.SPINNER)
            LivePhase.NOT_SENDING -> Chip("Not sending · still trying", ChipStyle.WARNING, micPill, Icon.WARNING)
            LivePhase.SENDING -> {
                val cam = f.camera && f.cameraStopped == null
                val mic = micOnAir && f.micStopped == null
                val stopped = listOfNotNull((if (f.cameraProblem != null) "camera" else "live video")
                    .takeIf { f.camera && f.cameraStopped != null },
                    "mic".takeIf { micOnAir && f.micStopped != null })
                val tail = if (stopped.isEmpty()) "" else " · " + stopped.joinToString(" and ") + " stopped"
                when {
                    cam && mic -> Chip("Sending camera + mic", ChipStyle.FILLED, micPill, Icon.ARROW_UP)
                    cam -> Chip("Sending camera$tail", ChipStyle.FILLED, micPill, Icon.ARROW_UP)
                    mic -> Chip("Sending mic$tail", ChipStyle.FILLED, micPill, Icon.ARROW_UP)
                    !f.camera && f.micWanted && micPill != null && f.micStopped == null ->
                        Chip("Still live · mic silent$tail", ChipStyle.OUTLINED, micPill, Icon.MINUS_CIRCLE)
                    // Nothing the person asked for goes out: never a filled "Sending".
                    else -> Chip("Not sending$tail", ChipStyle.WARNING, micPill, Icon.WARNING)
                }
            }
        }
        val cameraStopNote = if (f.phase == LivePhase.SENDING && f.camera && f.cameraStopped != null)
            if (f.cameraProblem != null) "Camera stopped: " + f.cameraProblem.replaceFirstChar { it.lowercase() } +
                (if (f.iso) " · the ISO needs the camera" else "")
            else "Live video not sent: " + f.cameraStopped.replaceFirstChar { it.lowercase() }
        else null
        val micStopNote = if (f.phase == LivePhase.SENDING && micOnAir && f.micStopped != null)
            "Mic stopped: " + f.micStopped.replaceFirstChar { it.lowercase() } else null
        val n = toCheck(f.readiness)
        val readiness = if (f.phase == LivePhase.IDLE && n > 0) "$n to check" else null
        val lowSpace = !f.iso && !f.isoWanted && f.isoProblem == "Not enough free space for the ISO"
        val banner = when {
            f.phase == LivePhase.IDLE && f.ended == EndReason.OPERATOR -> "Live ended: the studio ended your session."
            f.phase == LivePhase.IDLE && f.ended == EndReason.TAKEN_OVER -> "Live ended: another device took over this source."
            f.phase == LivePhase.IDLE && f.ended == EndReason.BATTERY -> "Ended: battery"
            f.phase != LivePhase.IDLE && f.personHold != null -> studio.conspect.cast.tv.live.session.PersonWords.line(f.personHold, f.isoWanted)
            f.phase != LivePhase.IDLE && f.otherDevice -> studio.conspect.cast.tv.live.session.PersonWords.OTHER_DEVICE
            f.phase != LivePhase.IDLE && f.refusal != null -> f.refusal
            lowSpace -> "ISO not recording · not enough free space"
            f.isoProblem != null -> f.isoProblem
            f.isoWanted && !f.iso -> "ISO recording not confirmed"
            cameraStopNote != null || micStopNote != null -> listOfNotNull(cameraStopNote, micStopNote).joinToString(" · ")
            f.phase != LivePhase.IDLE && f.switchNotice != null -> f.switchNotice
            (f.phase != LivePhase.IDLE || f.isoWanted) && f.batteryWarning != null -> f.batteryWarning
            f.phase != LivePhase.IDLE && f.lowLight != null -> f.lowLight
            f.inCall && f.phase != LivePhase.IDLE -> if (f.phase == LivePhase.SENDING && f.camera && f.cameraStopped == null)
                "Mic in call · the picture is still being sent" else "Mic in call · no mic sound is sent"
            f.muted && f.iso && f.phase != LivePhase.IDLE -> "Muted for live · still recording to ISO"
            else -> null
        }
        val live = f.phase != LivePhase.IDLE
        val cameraOk = f.camera && f.cameraProblem == null && !f.interruptionPreview
        val canSend = cameraOk || f.micWanted
        val micOff = !f.micWanted || micMuted || f.inCall || micStopNote != null
        val buttons = listOf(
            if (f.isoWanted) Button(Slot.STOP_ISO, "Hold to stop ISO", hold = true, icon = Icon.STOP)
            else if (live) Button(Slot.RECORD_ISO, "ISO off", enabled = false, icon = Icon.RECORD,
                spokenLabel = if (lowSpace) "ISO off · not enough free space · cannot start while live"
                    else "ISO off · cannot start while live")
            else if (!cameraOk) Button(Slot.RECORD_ISO, "ISO off", enabled = false, icon = Icon.RECORD,
                spokenLabel = "ISO off · requires the camera")
            else Button(Slot.RECORD_ISO, if (f.recordIsoOnStart) "ISO on" else "Record ISO", icon = Icon.RECORD,
                active = f.recordIsoOnStart, spokenLabel = if (f.recordIsoOnStart) "Record ISO on · tap to turn off"
                    else "Record ISO off · tap to turn on"),
            Button(Slot.MIC, when {
                !f.micWanted -> "Mic off"
                f.inCall -> "Mic in call"
                micMuted -> "Mic muted"
                micStopNote != null -> "Mic stopped"
                else -> "Mic on"
            },
                enabled = f.micAvailable && (live || !f.isoWanted) && !f.inCall && !f.interruptionPreview,
                amber = micMuted || f.inCall, icon = if (micOff) Icon.MIC_OFF else Icon.MIC, active = !micOff),
            when (f.phase) {
                LivePhase.IDLE -> Button(Slot.GO_LIVE, if (f.isoWanted) "Stop ISO to go live" else "Go live",
                    enabled = (canSend || f.interruptionPreview) && !f.isoWanted, icon = Icon.ARROW_UP, primary = true)
                // Capture can already be active during Connecting. Keep Stop available before the first send.
                else -> Button(Slot.STOP_LIVE, "Hold to stop live", hold = true, icon = Icon.STOP, primary = true)
            },
            // Lead (run 51904479070): "Return off" while live hid that this broadcast has no return at all.
            if (f.returnAvailable == false) Button(Slot.RETURN, "No return", enabled = false, icon = Icon.HEADPHONES)
            else Button(Slot.RETURN, if (f.returnOn) "Return on" else "Return off",
                enabled = live || !f.isoWanted, icon = Icon.HEADPHONES, active = f.returnOn),
            // Lead (#1070): with one camera nothing to switch to; during an ISO take the file keeps one camera's
            // orientation and size, so the switch waits and the button says why.
                when {
                f.cameraCount < 2 -> Button(Slot.SWITCH, ONE_CAMERA, enabled = false, icon = Icon.SWITCH)
                f.isoWanted -> Button(Slot.SWITCH, NOT_DURING_ISO, enabled = false, icon = Icon.SWITCH)
                f.switching -> Button(Slot.SWITCH, SWITCHING, enabled = false, icon = Icon.SPINNER)
                else -> Button(Slot.SWITCH, "Switch", enabled = cameraOk && (!live || f.camera), icon = Icon.SWITCH)
            },
        )
        val idle = f.phase == LivePhase.IDLE
        val n2 = n
        val right: Triple<String?, Icon?, Boolean> = when {
            idle && f.interruptionPreview -> Triple("Check your studio connection before you go live", Icon.HELP, false)
            idle && !canSend -> Triple("Camera and mic off · turn one on to go live", Icon.WARNING, true)
            idle && !f.camera -> Triple("Ready: mic only", Icon.CHECK, false)
            idle && f.cameraProblem != null -> Triple("Mic only: ${f.cameraProblem.replaceFirstChar { it.lowercase() }}", Icon.WARNING, true)
            idle -> Triple("Ready: " + if (f.micWanted) "camera + mic" else "camera", Icon.CHECK, false)
            f.phase == LivePhase.SENDING && f.overloaded -> Triple(OVERLOADED, Icon.WARNING, true)
            f.phase == LivePhase.SENDING && f.rttMs != null -> Triple(Quality.label(f.rttMs), Icon.SIGNAL, false)
            else -> Triple(null, null, false)
        }
        val micLabel = if (f.micWanted && micMuted && f.iso && live) "ISO only" else "Phone mic"
        val info = InfoRow("Phone mic", if (micOff) Icon.MIC_OFF else Icon.MIC, meterDim = micOff || (!live && !f.micWanted),
            isoOnly = micLabel == "ISO only", right = right.first, rightIcon = right.second, rightWarn = right.third)
        val tally = when (f.tally) {
            "on_programme" -> Chip("On air", ChipStyle.FILLED, icon = Icon.REC_DOT)
            "on_preview" -> Chip("In preview", ChipStyle.OUTLINED, icon = Icon.REC_DOT)
            "not_used" -> Chip("Not on air", ChipStyle.OUTLINED, icon = Icon.MINUS_CIRCLE)
            else -> Chip("Tally unknown", ChipStyle.OUTLINED, icon = Icon.HELP)
        }
        val rec = if (f.iso && f.sinceMs != null) "REC " + clock(f.nowMs - f.sinceMs) else null
        val noPicture = when {
            f.interruptionPreview -> "Camera preview is off after interruption"
            !f.camera -> "Camera off"
            f.cameraProblem != null -> f.cameraProblem
            else -> null
        }
        val title = if (!idle || n2 == 0) null
            else if (n2 == 1) ReadinessList.items(f.readiness).first.firstOrNull()?.let { it.headline ?: "${it.title}: ${it.state}" } ?: "1 to check"
            else "$n2 to check"
        val bannerKey = when {
            banner == null -> null
            banner == f.lowLight -> "slow-camera"
            banner == f.batteryWarning -> "battery:" + (batteryBand(banner) ?: banner)
            banner == f.isoProblem -> "iso:" + banner
            else -> banner
        }
        return Screen(chip, if (title != null) readiness else null, banner, buttons, meterInRow = f.fontScale < FOLD_SCALE,
            micLabel = micLabel, info = info, tally = tally, rec = rec, noPicture = noPicture, readinessTitle = title,
            bannerKey = bannerKey)
    }
}

/**
 * The link figure (lead: a word like "Good" from the round trip alone says nothing about loss or throughput). Only
 * the measured number until the word can come from round trip, send backlog and encoder step-downs together.
 */
internal object Quality {
    fun label(rttMs: Long) = "Round trip $rttMs ms"
}

/** h:mm:ss with two-digit hours (board: "REC 00:04:12"). */
internal fun clock(ms: Long): String {
    val t = (ms.coerceAtLeast(0) / 1000)
    return String.format(java.util.Locale.ROOT, "%02d:%02d:%02d", t / 3600, t / 60 % 60, t % 60)
}
