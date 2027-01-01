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
    /** Keep the Stop ISO action while the recorder opens, stalls or retries. */
    val isoUnavailable: Boolean = false,
    /** The recorder is unavailable because the camera gives no picture ([IsoStall.CAMERA]), not because of storage. */
    val isoNoPicture: Boolean = false,
)

/** Transitions that get their own alert. */
internal enum class OffScreenEvent {
    LEFT_WHILE_LIVE, NOT_SENDING, RESTORED, MIC_TAKEN, MIC_BACK, CAMERA_BACK,
    OPERATOR_ENDED, TAKEN_OVER, STORAGE_FULL, QUALITY_LOWERED, ISO_STALLED,
    /** The camera gives the recorder no picture; storage is not at fault. */
    ISO_NO_PICTURE,
    /** The other person holds ([studio.conspect.cast.tv.live.session.PersonReason]); each has its own alert. */
    MEMBER_REMOVED, ROLE_CHANGED, ENGINE_UNLINKED, USER_STOPPED, ORGANISATION_ENDED, ACCOUNT_ENDED, REVOKED,
    /** A lease refused because another device holds the source: retried. */
    OTHER_DEVICE,
    /** Battery crossed 15, 10 or 5 % unplugged ([BatteryWarning]): live continues. */
    BATTERY_LOW,
    /** The studio refused the picture: sound only, trying the picture again. */
    PICTURE_REFUSED,
    /** The studio refused the sound: picture only, trying the sound again. */
    SOUND_REFUSED,
}

internal enum class Priority { LOW, DEFAULT, HIGH }
internal enum class Cue { NONE, HAPTIC, SOUND_AND_HAPTIC }

/**
 * Every notification text. Each entry is one string resource ([key]); [LiveNotifications.res] maps them with an
 * exhaustive `when`, so a text with no resource cannot compile (run 51904479070: ISO_STALLED had a key but no mapping
 * and the alert killed the live process). [namesEngine] texts take `%1$s` in the private version and have a
 * `_public` twin.
 */
internal enum class Text(val namesEngine: Boolean = false) {
    LIVE_ALERT_BATTERY_LOW,
    LIVE_ALERT_BATTERY_LOW_TEXT,
    LIVE_ALERT_BATTERY_LOW_RECORDING,
    LIVE_ALERT_BATTERY_LOW_RECORDING_TEXT,
    LIVE_ALERT_ISO_STALLED_RECORDING,
    LIVE_ALERT_STORAGE_FULL_RECORDING,
    LIVE_ALERT_STORAGE_FULL_RECORDING_TEXT,
    LIVE_ALERT_MIC_TAKEN_RECORDING_TEXT,
    LIVE_ALERT_CALL_ENDED_RECORDING_TEXT,
    LIVE_TEXT_RECORDING_ONLY,
    LIVE_TITLE_ISO_UNAVAILABLE,
    LIVE_TEXT_ISO_UNAVAILABLE,
    LIVE_TEXT_ISO_NO_PICTURE,
    LIVE_TEXT_RECORDING_MIC_IN_CALL,
    LIVE_ALERT_CAMERA_BACK,
    LIVE_ALERT_CAMERA_BACK_TEXT,
    LIVE_ALERT_ISO_STALLED,
    LIVE_ALERT_ISO_NO_PICTURE,
    LIVE_ALERT_ISO_NO_PICTURE_TEXT,
    LIVE_ALERT_MEMBER_REMOVED,
    LIVE_ALERT_ROLE_CHANGED,
    LIVE_ALERT_ENGINE_UNLINKED(namesEngine = true),
    LIVE_ALERT_USER_STOPPED,
    LIVE_ALERT_ORGANISATION_ENDED,
    LIVE_ALERT_ACCOUNT_ENDED,
    LIVE_ALERT_REVOKED,
    LIVE_ALERT_OTHER_DEVICE,
    LIVE_ALERT_OTHER_DEVICE_TEXT,
    LIVE_ALERT_HELD_TEXT,
    LIVE_ALERT_HELD_RECORDING_TEXT,
    LIVE_ALERT_PICTURE_REFUSED,
    LIVE_ALERT_SOUND_REFUSED,
    LIVE_ALERT_REFUSED_TEXT,
    LIVE_ALERT_ISO_STALLED_TEXT,
    LIVE_ALERT_LEFT_TEXT(namesEngine = true),
    LIVE_ALERT_MIC_BACK,
    LIVE_ALERT_MIC_BACK_TEXT,
    LIVE_ALERT_MIC_TAKEN,
    LIVE_ALERT_CALL_ENDED,
    LIVE_ALERT_CALL_ENDED_TEXT,
    LIVE_ALERT_MIC_TAKEN_NO_PICTURE,
    LIVE_ALERT_ON_AIR_AGAIN,
    LIVE_ALERT_ON_AIR_CAMERA,
    LIVE_ALERT_ON_AIR_CAMERA_MIC,
    LIVE_ALERT_ON_AIR_MIC,
    LIVE_ALERT_OPEN_TO_GO_LIVE,
    LIVE_ALERT_OPERATOR_ENDED(namesEngine = true),
    LIVE_ALERT_PICTURE_STILL_SENT,
    LIVE_ALERT_QUALITY_LOWERED,
    LIVE_ALERT_QUALITY_LOWERED_TEXT,
    LIVE_ALERT_STORAGE_FULL,
    LIVE_ALERT_STORAGE_FULL_TEXT,
    LIVE_ALERT_TAKEN_OVER(namesEngine = true),
    LIVE_TEXT_AND_RECORDING,
    LIVE_TEXT_MIC_IN_CALL,
    LIVE_TEXT_MIC_MUTED,
    LIVE_TEXT_MIC_SILENT,
    LIVE_TEXT_NOT_SENDING_FOR,
    LIVE_TEXT_ONLY_STOP_ENDS,
    LIVE_TEXT_QUALITY_LOWERED,
    LIVE_TEXT_STILL_TRYING,
    LIVE_TITLE_NOT_SENDING,
    LIVE_TITLE_RECORDING_ONLY,
    LIVE_TITLE_SENDING_CAMERA(namesEngine = true),
    LIVE_TITLE_SENDING_CAMERA_MIC(namesEngine = true),
    LIVE_TITLE_SENDING_MIC(namesEngine = true),
    LIVE_TITLE_MIC_SILENT,
    LIVE_TITLE_STOPPING;

    val key: String get() = name.lowercase()
}

/** One alert: typed texts ([Text]); [title] and [text] are their resource names. */
internal data class Line(val titleText: Text, val bodyText: Text, val priority: Priority, val cue: Cue) {
    val title: String get() = titleText.key
    val text: String get() = bodyText.key
}

internal object NotificationModel {
    /** The ongoing notification's title and text, as resource names. */
    fun ongoing(f: OffScreenFacts): Pair<String, String> = ongoingText(f).let { (t, x) -> t.key to x.key }

    /** The ongoing notification's title and text. */
    fun ongoingText(f: OffScreenFacts): Pair<Text, Text> {
        val title = when (f.sending) {
            Sending.SENDING -> when {
                f.camera && f.micOn -> Text.LIVE_TITLE_SENDING_CAMERA_MIC
                f.camera -> Text.LIVE_TITLE_SENDING_CAMERA
                f.micOn -> Text.LIVE_TITLE_SENDING_MIC
                else -> Text.LIVE_TITLE_MIC_SILENT
            }
            Sending.NOT_SENDING -> Text.LIVE_TITLE_NOT_SENDING
            Sending.NOTHING_LIVE -> when {
                !f.iso -> Text.LIVE_TITLE_STOPPING
                f.isoUnavailable -> Text.LIVE_TITLE_ISO_UNAVAILABLE
                else -> Text.LIVE_TITLE_RECORDING_ONLY
            }
        }
        val text = when {
            // Live is stopped: mute, call and quality text all speak of a picture being sent.
            f.sending == Sending.NOTHING_LIVE -> when {
                !f.iso -> Text.LIVE_TEXT_ONLY_STOP_ENDS
                f.isoUnavailable -> isoUnavailableText(f)
                f.inCall && f.micWanted -> Text.LIVE_TEXT_RECORDING_MIC_IN_CALL
                else -> Text.LIVE_TEXT_RECORDING_ONLY
            }
            f.sending == Sending.NOT_SENDING && f.notSendingS >= 60 -> Text.LIVE_TEXT_NOT_SENDING_FOR
            f.sending == Sending.NOT_SENDING -> Text.LIVE_TEXT_STILL_TRYING
            title == Text.LIVE_TITLE_MIC_SILENT -> Text.LIVE_TEXT_MIC_SILENT
            f.inCall -> Text.LIVE_TEXT_MIC_IN_CALL
            f.micWanted && f.muted -> Text.LIVE_TEXT_MIC_MUTED
            f.qualityLowered -> Text.LIVE_TEXT_QUALITY_LOWERED
            f.iso && f.isoUnavailable -> isoUnavailableText(f)
            f.iso -> Text.LIVE_TEXT_AND_RECORDING
            else -> Text.LIVE_TEXT_ONLY_STOP_ENDS
        }
        return title to text
    }

    private fun isoUnavailableText(f: OffScreenFacts) =
        if (f.isoNoPicture) Text.LIVE_TEXT_ISO_NO_PICTURE else Text.LIVE_TEXT_ISO_UNAVAILABLE

    /**
     * Whether [e] may be posted. Once live is stopped only what concerns the recording is said: its own faults, the
     * battery, and a call silencing a wanted mic. Quality steps change the live encoder only.
     */
    fun applies(e: OffScreenEvent, f: OffScreenFacts): Boolean = f.sending != Sending.NOTHING_LIVE || when (e) {
        OffScreenEvent.ISO_STALLED, OffScreenEvent.ISO_NO_PICTURE, OffScreenEvent.STORAGE_FULL, OffScreenEvent.BATTERY_LOW -> f.iso
        OffScreenEvent.MIC_TAKEN, OffScreenEvent.MIC_BACK -> f.iso && f.micWanted
        else -> false
    }

    fun alert(e: OffScreenEvent, f: OffScreenFacts): Line =
        if (f.sending == Sending.NOTHING_LIVE) recordingAlert(e, liveAlert(e, f)) else liveAlert(e, f)

    /** The same alert (priority and cue) in words that claim nothing about live. */
    private fun recordingAlert(e: OffScreenEvent, line: Line): Line = when (e) {
        OffScreenEvent.BATTERY_LOW -> line.copy(titleText = Text.LIVE_ALERT_BATTERY_LOW_RECORDING,
            bodyText = Text.LIVE_ALERT_BATTERY_LOW_RECORDING_TEXT)
        OffScreenEvent.ISO_STALLED -> line.copy(titleText = Text.LIVE_ALERT_ISO_STALLED_RECORDING)
        OffScreenEvent.ISO_NO_PICTURE -> line // claims nothing about live
        OffScreenEvent.STORAGE_FULL -> line.copy(titleText = Text.LIVE_ALERT_STORAGE_FULL_RECORDING,
            bodyText = Text.LIVE_ALERT_STORAGE_FULL_RECORDING_TEXT)
        OffScreenEvent.MIC_TAKEN -> line.copy(bodyText = Text.LIVE_ALERT_MIC_TAKEN_RECORDING_TEXT)
        OffScreenEvent.MIC_BACK -> line.copy(titleText = Text.LIVE_ALERT_CALL_ENDED,
            bodyText = Text.LIVE_ALERT_CALL_ENDED_RECORDING_TEXT)
        else -> line // never posted: [applies]
    }

    private fun liveAlert(e: OffScreenEvent, f: OffScreenFacts): Line = when (e) {
        OffScreenEvent.LEFT_WHILE_LIVE -> Line(ongoingText(f).first, Text.LIVE_ALERT_LEFT_TEXT, Priority.DEFAULT, Cue.HAPTIC)
        OffScreenEvent.NOT_SENDING -> Line(Text.LIVE_TITLE_NOT_SENDING, Text.LIVE_TEXT_STILL_TRYING, Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.RESTORED -> if (!f.camera && !f.micOn)
            Line(Text.LIVE_TITLE_MIC_SILENT, Text.LIVE_TEXT_MIC_SILENT, Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        else Line(Text.LIVE_ALERT_ON_AIR_AGAIN,
            if (f.camera && f.micOn) Text.LIVE_ALERT_ON_AIR_CAMERA_MIC else if (f.camera) Text.LIVE_ALERT_ON_AIR_CAMERA else Text.LIVE_ALERT_ON_AIR_MIC,
            Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.MIC_TAKEN -> Line(Text.LIVE_ALERT_MIC_TAKEN,
            if (f.sending == Sending.SENDING && f.camera) Text.LIVE_ALERT_PICTURE_STILL_SENT else Text.LIVE_ALERT_MIC_TAKEN_NO_PICTURE,
            Priority.HIGH, Cue.HAPTIC)
        OffScreenEvent.MIC_BACK -> if (f.sending == Sending.SENDING && f.camera && f.micOn)
            Line(Text.LIVE_ALERT_MIC_BACK, Text.LIVE_ALERT_MIC_BACK_TEXT, Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        else Line(Text.LIVE_ALERT_CALL_ENDED, Text.LIVE_ALERT_CALL_ENDED_TEXT, Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.CAMERA_BACK -> Line(Text.LIVE_ALERT_CAMERA_BACK, Text.LIVE_ALERT_CAMERA_BACK_TEXT, Priority.DEFAULT, Cue.HAPTIC)
        OffScreenEvent.OPERATOR_ENDED -> held(Text.LIVE_ALERT_OPERATOR_ENDED, f)
        OffScreenEvent.TAKEN_OVER -> held(Text.LIVE_ALERT_TAKEN_OVER, f)
        OffScreenEvent.MEMBER_REMOVED -> held(Text.LIVE_ALERT_MEMBER_REMOVED, f)
        OffScreenEvent.ROLE_CHANGED -> held(Text.LIVE_ALERT_ROLE_CHANGED, f)
        OffScreenEvent.ENGINE_UNLINKED -> held(Text.LIVE_ALERT_ENGINE_UNLINKED, f)
        OffScreenEvent.USER_STOPPED -> held(Text.LIVE_ALERT_USER_STOPPED, f)
        OffScreenEvent.ORGANISATION_ENDED -> held(Text.LIVE_ALERT_ORGANISATION_ENDED, f)
        OffScreenEvent.ACCOUNT_ENDED -> held(Text.LIVE_ALERT_ACCOUNT_ENDED, f)
        OffScreenEvent.REVOKED -> held(Text.LIVE_ALERT_REVOKED, f)
        OffScreenEvent.OTHER_DEVICE -> Line(Text.LIVE_ALERT_OTHER_DEVICE, Text.LIVE_ALERT_OTHER_DEVICE_TEXT, Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.STORAGE_FULL -> Line(Text.LIVE_ALERT_STORAGE_FULL, Text.LIVE_ALERT_STORAGE_FULL_TEXT, Priority.HIGH, Cue.HAPTIC)
        OffScreenEvent.ISO_STALLED -> Line(Text.LIVE_ALERT_ISO_STALLED, Text.LIVE_ALERT_ISO_STALLED_TEXT, Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.ISO_NO_PICTURE -> Line(Text.LIVE_ALERT_ISO_NO_PICTURE, Text.LIVE_ALERT_ISO_NO_PICTURE_TEXT, Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.BATTERY_LOW -> Line(Text.LIVE_ALERT_BATTERY_LOW, Text.LIVE_ALERT_BATTERY_LOW_TEXT, Priority.HIGH, Cue.HAPTIC)
        OffScreenEvent.PICTURE_REFUSED -> Line(Text.LIVE_ALERT_PICTURE_REFUSED, Text.LIVE_ALERT_REFUSED_TEXT, Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.SOUND_REFUSED -> Line(Text.LIVE_ALERT_SOUND_REFUSED, Text.LIVE_ALERT_REFUSED_TEXT, Priority.HIGH, Cue.SOUND_AND_HAPTIC)
        OffScreenEvent.QUALITY_LOWERED -> Line(Text.LIVE_ALERT_QUALITY_LOWERED, Text.LIVE_ALERT_QUALITY_LOWERED_TEXT, Priority.LOW, Cue.NONE)
    }

    /** Sending held for a person: never an end; the recording goes on if there is one. */
    private fun held(title: Text, f: OffScreenFacts) =
        Line(title, if (f.iso && !f.isoUnavailable) Text.LIVE_ALERT_HELD_RECORDING_TEXT else Text.LIVE_ALERT_HELD_TEXT, Priority.HIGH, Cue.SOUND_AND_HAPTIC)

    /** The alert for a person hold. */
    fun personEvent(r: studio.conspect.cast.tv.live.session.PersonReason): OffScreenEvent = when (r) {
        studio.conspect.cast.tv.live.session.PersonReason.TAKEN_OVER -> OffScreenEvent.TAKEN_OVER
        studio.conspect.cast.tv.live.session.PersonReason.OPERATOR_ENDED -> OffScreenEvent.OPERATOR_ENDED
        studio.conspect.cast.tv.live.session.PersonReason.MEMBER_REMOVED -> OffScreenEvent.MEMBER_REMOVED
        studio.conspect.cast.tv.live.session.PersonReason.ROLE_CHANGED -> OffScreenEvent.ROLE_CHANGED
        studio.conspect.cast.tv.live.session.PersonReason.ENGINE_UNLINKED -> OffScreenEvent.ENGINE_UNLINKED
        studio.conspect.cast.tv.live.session.PersonReason.USER_STOPPED -> OffScreenEvent.USER_STOPPED
        studio.conspect.cast.tv.live.session.PersonReason.ORGANISATION_ENDED -> OffScreenEvent.ORGANISATION_ENDED
        studio.conspect.cast.tv.live.session.PersonReason.ACCOUNT_ENDED -> OffScreenEvent.ACCOUNT_ENDED
        studio.conspect.cast.tv.live.session.PersonReason.REVOKED -> OffScreenEvent.REVOKED
    }

    /** Keys whose text names the engine: only these take `%1$s`, and only in the private version. */
    val NAMES_ENGINE: Set<String> = Text.entries.filter { it.namesEngine }.map { it.key }.toSet()
}
