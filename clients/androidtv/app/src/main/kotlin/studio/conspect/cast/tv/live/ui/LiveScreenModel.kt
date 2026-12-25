package studio.conspect.cast.tv.live.ui

import studio.conspect.cast.tv.live.service.CheckRow
import studio.conspect.cast.tv.live.service.CheckState

/**
 * What the live screen shows (boards r4-05, r4-27, round 4 with the lead's changes), pure so every rule is tested:
 * - Go live is always one tap. Readiness is a chip ("3 to check") on the preview, never a sheet after the tap.
 * - Only "Sending" is a filled chip. Connecting, Not live and Not sending are outlined.
 * - MIC MUTED and MIC IN CALL use the same amber pill; the picture is still sent.
 * - Stop live and Stop ISO are two separate hold-to-stop slots with different glyphs.
 * - Ended by the operator or taken over: the reason is shown and Go live is one tap again.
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
)

internal data class Chip(val text: String, val style: ChipStyle, val pill: String? = null)

internal enum class Slot { RECORD_ISO, STOP_ISO, MIC, GO_LIVE, GOING_LIVE, STOP_LIVE, RETURN, SWITCH }

internal data class Button(val slot: Slot, val label: String, val enabled: Boolean = true, val hold: Boolean = false,
    val amber: Boolean = false)

internal data class Screen(
    val chip: Chip,
    /** "3 to check", or null when nothing is left to check. Never shown while live. */
    val readinessChip: String?,
    val banner: String?,
    val buttons: List<Button>,
    val meterInRow: Boolean,
    val micLabel: String,
)

internal object LiveScreenModel {
    const val FOLD_SCALE = 1.75f

    fun toCheck(rows: List<CheckRow>) = rows.count { it.state != CheckState.OK }

    fun screen(f: ScreenFacts): Screen {
        val micPill = when {
            f.phase != LivePhase.SENDING && f.phase != LivePhase.NOT_SENDING -> null
            f.inCall -> "MIC IN CALL"
            f.micWanted && f.muted -> "MIC MUTED"
            else -> null
        }
        val micOnAir = f.micWanted && micPill == null
        val chip = when (f.phase) {
            LivePhase.IDLE -> Chip("Not live · nothing sent", ChipStyle.OUTLINED)
            LivePhase.CONNECTING -> Chip("Connecting…", ChipStyle.OUTLINED)
            LivePhase.NOT_SENDING -> Chip("Not sending · still trying", ChipStyle.WARNING, micPill)
            LivePhase.SENDING -> Chip(when {
                f.camera && micOnAir -> "Sending camera + mic"
                f.camera -> "Sending camera"
                else -> "Sending mic"
            }, ChipStyle.FILLED, micPill)
        }
        val n = toCheck(f.readiness)
        val readiness = if (f.phase == LivePhase.IDLE && n > 0) "$n to check" else null
        val banner = when {
            f.phase == LivePhase.IDLE && f.ended == EndReason.OPERATOR -> "Live ended: the studio ended your session. Go live is one tap again."
            f.phase == LivePhase.IDLE && f.ended == EndReason.TAKEN_OVER -> "Live ended: another device took over this source. Go live is one tap again."
            f.phase == LivePhase.IDLE && f.ended == EndReason.BATTERY -> "Ended: battery"
            f.inCall && f.phase != LivePhase.IDLE -> "Mic in call · the picture is still being sent"
            f.muted && f.iso && f.phase != LivePhase.IDLE -> "Muted for live · still recording to ISO"
            else -> null
        }
        val live = f.phase != LivePhase.IDLE
        val buttons = listOf(
            if (f.iso) Button(Slot.STOP_ISO, "Hold to stop ISO", hold = true) else Button(Slot.RECORD_ISO, "Record ISO"),
            Button(Slot.MIC, when { !f.micWanted -> "Mic off"; f.inCall -> "Mic in call"; f.muted -> "Mic muted"; else -> "Mic on" },
                enabled = !f.inCall, amber = f.muted || f.inCall),
            when (f.phase) {
                LivePhase.IDLE -> Button(Slot.GO_LIVE, "Go live")
                // The tap was taken: a second tap does nothing; Cancel lives in the banner.
                LivePhase.CONNECTING -> Button(Slot.GOING_LIVE, "Going live", enabled = false)
                else -> Button(Slot.STOP_LIVE, "Hold to stop live", hold = true)
            },
            Button(Slot.RETURN, if (f.returnOn) "Return on" else "Return off"),
            Button(Slot.SWITCH, "Switch", enabled = !live || f.camera),
        )
        return Screen(chip, readiness, banner, buttons, meterInRow = f.fontScale < FOLD_SCALE,
            micLabel = if (f.micWanted && f.muted && f.iso && live) "ISO only" else "Phone mic")
    }
}
