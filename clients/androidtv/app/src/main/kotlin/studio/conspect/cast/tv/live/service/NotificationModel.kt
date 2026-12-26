package studio.conspect.cast.tv.live.service

/**
 * What the live notification says off-screen (lead's MUST 1, #1070), pure so every state is tested. The persistent
 * notification never says Sending unless the engine confirms media is arriving now. Transitions that need the user's
 * attention post a separate high-priority alert with a cue; steady states stay on the quiet, ongoing one.
 *
 * The lock-screen ("public") version carries the state and the Mute/Stop actions but no engine or organisation name,
 * for users who hide sensitive notification content.
 */
internal enum class Sending { SENDING, NOT_SENDING, NOTHING_LIVE }

internal data class OffScreenFacts(
    val sending: Sending,
    val camera: Boolean,
    /** Mic is being sent (wanted, not muted, not in a call). */
    val micOn: Boolean,
    val micWanted: Boolean,
    val muted: Boolean,
    val inCall: Boolean,
    val iso: Boolean,
    /** Seconds since media last reached the engine, while NOT_SENDING. */
    val notSendingS: Long,
    val qualityLowered: Boolean,
)

/** Transitions that get their own alert. */
internal enum class OffScreenEvent {
    LEFT_WHILE_LIVE, NOT_SENDING, RESTORED, MIC_TAKEN, MIC_BACK, CAMERA_BACK,
    OPERATOR_ENDED, TAKEN_OVER, STORAGE_FULL, QUALITY_LOWERED, ISO_STALLED,
}

internal enum class Priority { LOW, DEFAULT, HIGH }
internal enum class Cue { NONE, HAPTIC, SOUND_AND_HAPTIC }

/** Text keys map one to one to string resources; [engine] fills `%1$s` only in the private version. */
internal data class Line(val title: String, val text: String, val priority: Priority, val cue: Cue)

internal object NotificationModel {
    /** The ongoing notification's title and text. */
    fun ongoing(f: OffScreenFacts): Pair<String, String> {
        val title = when (f.sending) {
            Sending.SENDING -> when {
                f.camera && f.micOn -> "live_title_sending_camera_mic"
                f.camera -> "live_title_sending_camera"
                else -> "live_title_sending_mic"
            }
            Sending.NOT_SENDING -> "live_title_not_sending"
            Sending.NOTHING_LIVE -> if (f.iso) "live_title_recording_only" else "live_title_stopping"
        }
        val text = when {
            f.sending == Sending.NOT_SENDING && f.notSendingS >= 60 -> "live_text_not_sending_for"
            f.sending == Sending.NOT_SENDING -> "live_text_still_trying"
            f.inCall -> "live_text_mic_in_call"
            f.micWanted && f.muted -> "live_text_mic_muted"
            f.qualityLowered -> "live_text_quality_lowered"
            f.iso -> "live_text_and_recording"
            else -> "live_text_only_stop_ends"
        }
        return title to text
    }

    fun alert(e: OffScreenEvent, f: OffScreenFacts): Line = when (e) {
        OffScreenEvent.LEFT_WHILE_LIVE -> Line(ongoing(f).first, "live_alert_left_text", Priority.DEFAULT, Cue.HAPTIC)
        OffScreenEvent.NOT_SENDING -> Line("live_title_not_sending", "live_text_still_trying", Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.RESTORED -> Line("live_alert_on_air_again",
            if (f.camera && f.micOn) "live_alert_on_air_camera_mic" else if (f.camera) "live_alert_on_air_camera" else "live_alert_on_air_mic",
            Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.MIC_TAKEN -> Line("live_alert_mic_taken", "live_alert_picture_still_sent", Priority.HIGH, Cue.HAPTIC)
        OffScreenEvent.MIC_BACK -> Line("live_alert_mic_back", "live_alert_mic_back_text", Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.CAMERA_BACK -> Line("live_alert_camera_back", "live_alert_camera_back_text", Priority.DEFAULT, Cue.HAPTIC)
        OffScreenEvent.OPERATOR_ENDED -> Line("live_alert_operator_ended", "live_alert_open_to_go_live", Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.TAKEN_OVER -> Line("live_alert_taken_over", "live_alert_open_to_go_live", Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.STORAGE_FULL -> Line("live_alert_storage_full", "live_alert_storage_full_text", Priority.HIGH, Cue.HAPTIC)
        OffScreenEvent.ISO_STALLED -> Line("live_alert_iso_stalled", "live_alert_iso_stalled_text", Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.QUALITY_LOWERED -> Line("live_alert_quality_lowered", "live_alert_quality_lowered_text", Priority.LOW, Cue.NONE)
    }

    /** Keys whose text names the engine: only these take `%1$s`, and only in the private version. */
    val NAMES_ENGINE = setOf("live_title_sending_camera_mic", "live_title_sending_camera", "live_title_sending_mic",
        "live_alert_left_text", "live_alert_operator_ended", "live_alert_taken_over")
}
