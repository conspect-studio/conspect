package studio.conspect.cast.tv.live.service

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import studio.conspect.cast.tv.R

/**
 * Notifications for the live service (boards r4-15 and r4-28, #1070). The texts come from [NotificationModel].
 *
 * - The persistent notification is quiet and ongoing. It shows Mute/Unmute, Stop live, and Stop recording when an ISO
 *   runs; the two stops are separate actions. Stop live confirms in place. Swiping the notification away re-posts it
 *   ([LiveService.ACTION_DISMISSED]); nothing stops.
 * - Transitions while the user is away go on the alert channel, with their priority and cue.
 * - Every notification has a redacted public version for the lock screen: the state and the actions, but no
 *   destination or organisation name. The private version names the destination only through the `%1$s` keys of
 *   [NotificationModel.NAMES_ENGINE]. No URL, token or host appears anywhere.
 */
internal object LiveNotifications {
    const val CHANNEL_LIVE = "live"
    const val CHANNEL_ALERT = "live-alert"
    const val CHANNEL_QUIET = "live-quiet"
    /** High importance, vibration only: transitions whose cue is a haptic (board r4-28). */
    const val CHANNEL_HAPTIC = "live-haptic"
    const val ID_LIVE = 1070
    const val ID_ALERT = 1071
    const val ID_SIGNIN = 1073
    const val ID_EVENT = 1072
    private const val ID_ISO_SAVE_FAILURE = 1074
    const val ISO_SAVE_FAILURE = "ISO save did not finish · check the library after reopening the app"

    /** Publication can finish after the Live service and its notification have gone away. */
    fun reportIsoSaveFailure(context: Context) {
        android.util.Log.w("RigIso", "ISO publication failed")
        runCatching {
            channels(context)
            val manager = context.getSystemService(NotificationManager::class.java)
            if (manager != null && manager.areNotificationsEnabled()) {
                manager.notify(ID_ISO_SAVE_FAILURE, isoFailed(context, ISO_SAVE_FAILURE, onlyOnce = true))
            } else {
                android.widget.Toast.makeText(context, ISO_SAVE_FAILURE, android.widget.Toast.LENGTH_LONG).show()
            }
        }.onFailure { android.util.Log.w("RigIso", "ISO save alert unavailable: ${it.javaClass.simpleName}") }
    }

    fun channels(context: Context) {
        if (Build.VERSION.SDK_INT < 26) return
        val nm = context.getSystemService(NotificationManager::class.java) ?: return
        nm.createNotificationChannel(NotificationChannel(CHANNEL_LIVE, context.getString(R.string.live_channel),
            NotificationManager.IMPORTANCE_LOW).apply { setShowBadge(false); lockscreenVisibility = Notification.VISIBILITY_PRIVATE })
        nm.createNotificationChannel(NotificationChannel(CHANNEL_ALERT, context.getString(R.string.live_alert_channel),
            NotificationManager.IMPORTANCE_HIGH).apply { enableVibration(true); lockscreenVisibility = Notification.VISIBILITY_PRIVATE })
        nm.createNotificationChannel(NotificationChannel(CHANNEL_HAPTIC, context.getString(R.string.live_haptic_channel),
            NotificationManager.IMPORTANCE_HIGH).apply { setSound(null, null); enableVibration(true); lockscreenVisibility = Notification.VISIBILITY_PRIVATE })
        nm.createNotificationChannel(NotificationChannel(CHANNEL_QUIET, context.getString(R.string.live_quiet_channel),
            NotificationManager.IMPORTANCE_LOW).apply { setShowBadge(false) })
    }

    /** Text to resource: exhaustive, so a [Text] with no string cannot compile. Engine-naming texts have a `_public` twin. */
    internal fun res(t: Text, public: Boolean): Int = when (t) {
        Text.LIVE_TITLE_SENDING_CAMERA_MIC -> if (public) R.string.live_title_sending_camera_mic_public else R.string.live_title_sending_camera_mic
        Text.LIVE_TITLE_SENDING_CAMERA -> if (public) R.string.live_title_sending_camera_public else R.string.live_title_sending_camera
        Text.LIVE_TITLE_SENDING_MIC -> if (public) R.string.live_title_sending_mic_public else R.string.live_title_sending_mic
        Text.LIVE_ALERT_LEFT_TEXT -> if (public) R.string.live_alert_left_text_public else R.string.live_alert_left_text
        Text.LIVE_ALERT_OPERATOR_ENDED -> if (public) R.string.live_alert_operator_ended_public else R.string.live_alert_operator_ended
        Text.LIVE_ALERT_TAKEN_OVER -> if (public) R.string.live_alert_taken_over_public else R.string.live_alert_taken_over
        Text.LIVE_TITLE_NOT_SENDING -> R.string.live_title_not_sending
        Text.LIVE_TITLE_MIC_SILENT -> R.string.live_title_mic_silent
        Text.LIVE_TITLE_RECORDING_ONLY -> R.string.live_title_recording_only
        Text.LIVE_TITLE_ISO_UNAVAILABLE -> R.string.live_title_iso_unavailable
        Text.LIVE_TEXT_ISO_UNAVAILABLE -> R.string.live_text_iso_unavailable
        Text.LIVE_TEXT_ISO_NO_PICTURE -> R.string.live_text_iso_no_picture
        Text.LIVE_TITLE_STOPPING -> R.string.live_title_stopping
        Text.LIVE_TEXT_NOT_SENDING_FOR -> R.string.live_text_not_sending_for
        Text.LIVE_TEXT_STILL_TRYING -> R.string.live_text_still_trying
        Text.LIVE_TEXT_MIC_IN_CALL -> R.string.live_text_mic_in_call
        Text.LIVE_TEXT_MIC_MUTED -> R.string.live_text_mic_muted
        Text.LIVE_TEXT_MIC_SILENT -> R.string.live_text_mic_silent
        Text.LIVE_TEXT_QUALITY_LOWERED -> R.string.live_text_quality_lowered
        Text.LIVE_TEXT_AND_RECORDING -> R.string.live_text_and_recording
        Text.LIVE_TEXT_ONLY_STOP_ENDS -> R.string.live_text_only_stop_ends
        Text.LIVE_ALERT_ON_AIR_AGAIN -> R.string.live_alert_on_air_again
        Text.LIVE_ALERT_ON_AIR_CAMERA_MIC -> R.string.live_alert_on_air_camera_mic
        Text.LIVE_ALERT_ON_AIR_CAMERA -> R.string.live_alert_on_air_camera
        Text.LIVE_ALERT_ON_AIR_MIC -> R.string.live_alert_on_air_mic
        Text.LIVE_ALERT_MIC_TAKEN -> R.string.live_alert_mic_taken
        Text.LIVE_ALERT_MIC_TAKEN_NO_PICTURE -> R.string.live_alert_mic_taken_no_picture
        Text.LIVE_ALERT_CALL_ENDED -> R.string.live_alert_call_ended
        Text.LIVE_ALERT_CALL_ENDED_TEXT -> R.string.live_alert_call_ended_text
        Text.LIVE_ALERT_PICTURE_STILL_SENT -> R.string.live_alert_picture_still_sent
        Text.LIVE_ALERT_MIC_BACK -> R.string.live_alert_mic_back
        Text.LIVE_ALERT_MIC_BACK_TEXT -> R.string.live_alert_mic_back_text
        Text.LIVE_ALERT_BATTERY_LOW_RECORDING -> R.string.live_alert_battery_low_recording
        Text.LIVE_ALERT_BATTERY_LOW_RECORDING_TEXT -> R.string.live_alert_battery_low_recording_text
        Text.LIVE_ALERT_ISO_STALLED_RECORDING -> R.string.live_alert_iso_stalled_recording
        Text.LIVE_ALERT_STORAGE_FULL_RECORDING -> R.string.live_alert_storage_full_recording
        Text.LIVE_ALERT_STORAGE_FULL_RECORDING_TEXT -> R.string.live_alert_storage_full_recording_text
        Text.LIVE_ALERT_MIC_TAKEN_RECORDING_TEXT -> R.string.live_alert_mic_taken_recording_text
        Text.LIVE_ALERT_CALL_ENDED_RECORDING_TEXT -> R.string.live_alert_call_ended_recording_text
        Text.LIVE_TEXT_RECORDING_ONLY -> R.string.live_text_recording_only
        Text.LIVE_TEXT_RECORDING_MIC_IN_CALL -> R.string.live_text_recording_mic_in_call
        Text.LIVE_ALERT_CAMERA_BACK -> R.string.live_alert_camera_back
        Text.LIVE_ALERT_CAMERA_BACK_TEXT -> R.string.live_alert_camera_back_text
        Text.LIVE_ALERT_OPEN_TO_GO_LIVE -> R.string.live_alert_open_to_go_live
        Text.LIVE_ALERT_STORAGE_FULL -> R.string.live_alert_storage_full
        Text.LIVE_ALERT_STORAGE_FULL_TEXT -> R.string.live_alert_storage_full_text
        Text.LIVE_ALERT_QUALITY_LOWERED -> R.string.live_alert_quality_lowered
        Text.LIVE_ALERT_QUALITY_LOWERED_TEXT -> R.string.live_alert_quality_lowered_text
        Text.LIVE_ALERT_BATTERY_LOW -> R.string.live_alert_battery_low
        Text.LIVE_ALERT_BATTERY_LOW_TEXT -> R.string.live_alert_battery_low_text
        Text.LIVE_ALERT_ENGINE_UNLINKED -> if (public) R.string.live_alert_engine_unlinked_public else R.string.live_alert_engine_unlinked
        Text.LIVE_ALERT_MEMBER_REMOVED -> R.string.live_alert_member_removed
        Text.LIVE_ALERT_ROLE_CHANGED -> R.string.live_alert_role_changed
        Text.LIVE_ALERT_USER_STOPPED -> R.string.live_alert_user_stopped
        Text.LIVE_ALERT_ORGANISATION_ENDED -> R.string.live_alert_organisation_ended
        Text.LIVE_ALERT_ACCOUNT_ENDED -> R.string.live_alert_account_ended
        Text.LIVE_ALERT_REVOKED -> R.string.live_alert_revoked
        Text.LIVE_ALERT_OTHER_DEVICE -> R.string.live_alert_other_device
        Text.LIVE_ALERT_OTHER_DEVICE_TEXT -> R.string.live_alert_other_device_text
        Text.LIVE_ALERT_HELD_TEXT -> R.string.live_alert_held_text
        Text.LIVE_ALERT_HELD_RECORDING_TEXT -> R.string.live_alert_held_recording_text
        Text.LIVE_ALERT_PICTURE_REFUSED -> R.string.live_alert_picture_refused
        Text.LIVE_ALERT_SOUND_REFUSED -> R.string.live_alert_sound_refused
        Text.LIVE_ALERT_REFUSED_TEXT -> R.string.live_alert_refused_text
        Text.LIVE_ALERT_ISO_STALLED -> R.string.live_alert_iso_stalled
        Text.LIVE_ALERT_ISO_STALLED_TEXT -> R.string.live_alert_iso_stalled_text
        Text.LIVE_ALERT_ISO_NO_PICTURE -> R.string.live_alert_iso_no_picture
        Text.LIVE_ALERT_ISO_NO_PICTURE_TEXT -> R.string.live_alert_iso_no_picture_text
    }

    /** Model key (a [Text] name) to resource; an unknown key throws (only tests pass keys). */
    internal fun res(key: String, public: Boolean): Int = res(Text.valueOf(key.uppercase()), public)

    private fun text(context: Context, t: Text, public: Boolean, destination: String?): String =
        if (t.namesEngine && !public && destination != null) context.getString(res(t, false), destination)
        else context.getString(res(t, t.namesEngine))

    private fun builder(context: Context, channel: String): Notification.Builder =
        if (Build.VERSION.SDK_INT >= 26) Notification.Builder(context, channel)
        else @Suppress("DEPRECATION") Notification.Builder(context)

    fun savingIso(context: Context): Notification = builder(context, CHANNEL_LIVE)
        .setSmallIcon(R.drawable.ic_cast_inline).setContentTitle(context.getString(R.string.live_iso_saving))
        .setOngoing(true).setOnlyAlertOnce(true).build()

    private fun service(context: Context, action: String, code: Int): PendingIntent =
        PendingIntent.getService(context, code, Intent(context, LiveService::class.java).setAction(action),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)

    // Intent extras do not participate in PendingIntent identity. In particular, do not update an
    // old public/private action so it points at a newer confirmation.
    internal fun stopAskIntent(context: Context, startedAtMs: Long): Intent =
        Intent(context, LiveService::class.java).setAction(LiveService.ACTION_STOP_ASK)
            .setData(Uri.parse("conspect-live-stop:$startedAtMs"))

    internal fun stopPromptIntent(context: Context, action: String, prompt: StopPrompt): Intent =
        Intent(context, LiveService::class.java).setAction(action)
            .setData(Uri.parse("conspect-live-stop:${prompt.token}"))

    private fun stopAction(context: Context, icon: Int, label: Int, intent: Intent): Notification.Action =
        @Suppress("DEPRECATION") Notification.Action.Builder(icon, context.getString(label),
            PendingIntent.getService(context, 0, intent, PendingIntent.FLAG_IMMUTABLE)).build()

    private fun open(context: Context, resume: Boolean): PendingIntent {
        val i = Intent(context, studio.conspect.cast.tv.link.ShellActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        if (resume) i.action = LiveService.ACTION_RESUME_TAP
        return PendingIntent.getActivity(context, if (resume) 11 else 10, i,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
    }

    private fun action(context: Context, icon: Int, label: Int, action: String, code: Int): Notification.Action =
        @Suppress("DEPRECATION") Notification.Action.Builder(icon, context.getString(label), service(context, action, code)).build()

    /** The persistent notification; [public] builds the lock-screen version. */
    fun live(context: Context, s: LiveSummary): Notification = liveVersion(context, s, public = false)
        .setPublicVersion(liveVersion(context, s, public = true).build()).build()

    private fun liveVersion(context: Context, s: LiveSummary, public: Boolean): Notification.Builder {
        val (titleKey, textKey) = NotificationModel.ongoingText(s.facts)
        val title = if (s.stopPrompt != null) context.getString(R.string.live_stop_ask_title) else text(context, titleKey, public, s.destination)
        val body = if (s.stopPrompt != null) context.getString(when {
            !s.facts.iso -> R.string.live_stop_ask_text
            s.facts.isoUnavailable -> R.string.live_text_iso_unavailable
            else -> R.string.live_stop_ask_text_iso
        })
            else text(context, textKey, public, s.destination)
        val b = builder(context, CHANNEL_LIVE)
            .setSmallIcon(R.drawable.ic_cast_inline)
            .setContentTitle(title)
            .setContentText(body)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setShowWhen(true).setUsesChronometer(true).setWhen(s.sinceWallMs)
            .setContentIntent(open(context, resume = false))
            .setDeleteIntent(service(context, LiveService.ACTION_DISMISSED, 3))
            .setCategory(Notification.CATEGORY_SERVICE)
            .setVisibility(if (public) Notification.VISIBILITY_PUBLIC else Notification.VISIBILITY_PRIVATE)
        if (s.stopPrompt != null) {
            b.addAction(stopAction(context, R.drawable.ic_stop_live, R.string.live_stop_confirm,
                stopPromptIntent(context, LiveService.ACTION_STOP_CONFIRMED, s.stopPrompt)))
            b.addAction(stopAction(context, R.drawable.ic_cast_inline, R.string.live_keep_sending,
                stopPromptIntent(context, LiveService.ACTION_STOP_CANCEL, s.stopPrompt)))
        } else {
            if (s.facts.micWanted && s.live) b.addAction(action(context, R.drawable.ic_mic_mute,
                if (s.facts.muted) R.string.live_unmute else R.string.live_mute, LiveService.ACTION_TOGGLE_MUTE, 1))
            if (s.live) b.addAction(stopAction(context, R.drawable.ic_stop_live, R.string.live_stop,
                stopAskIntent(context, s.startedAtMs)))
            // The ISO's own stop, with its own glyph; never on the lock-screen version (a recording is not "live").
            if (s.facts.iso && !public) b.addAction(action(context, R.drawable.ic_stop_iso, R.string.live_stop_iso, LiveService.ACTION_STOP_ISO, 6))
        }
        if (Build.VERSION.SDK_INT >= 31) b.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
        return b
    }

    /** A transition while away (board r4-28): its own priority and cue; the public version names nothing. */
    fun event(context: Context, e: OffScreenEvent, s: LiveSummary, quiet: Boolean = false): Notification {
        val line = NotificationModel.alert(e, s.facts)
        fun version(public: Boolean): Notification.Builder {
            // The channel carries the cue on Android 8+: sound + haptic, haptic only, or nothing.
            val channel = when (line.cue) { Cue.SOUND_AND_HAPTIC -> CHANNEL_ALERT; Cue.HAPTIC -> CHANNEL_HAPTIC; Cue.NONE -> CHANNEL_QUIET }
            val body = text(context, line.bodyText, public, s.destination)
            val b = builder(context, channel).setSmallIcon(R.drawable.ic_cast_inline)
                .setContentTitle(text(context, line.titleText, public, s.destination)).setContentText(body)
                .setStyle(Notification.BigTextStyle().bigText(body))
                .setContentIntent(open(context, resume = false)).setAutoCancel(true).setOnlyAlertOnce(quiet)
                .setVisibility(if (public) Notification.VISIBILITY_PUBLIC else Notification.VISIBILITY_PRIVATE)
                .setCategory(if (line.priority == Priority.HIGH) Notification.CATEGORY_STATUS else Notification.CATEGORY_SERVICE)
            if (Build.VERSION.SDK_INT >= 26) b.setTimeoutAfter(if (line.priority == Priority.HIGH) 60_000 else 10_000)
            else @Suppress("DEPRECATION") {
                b.setPriority(when (line.priority) {
                    Priority.HIGH -> Notification.PRIORITY_HIGH; Priority.DEFAULT -> Notification.PRIORITY_DEFAULT
                    Priority.LOW -> Notification.PRIORITY_LOW })
                b.setDefaults(when (line.cue) { Cue.SOUND_AND_HAPTIC -> Notification.DEFAULT_ALL; Cue.HAPTIC -> Notification.DEFAULT_VIBRATE; Cue.NONE -> 0 })
            }
            return b
        }
        return version(false).setPublicVersion(version(true).build()).build()
    }

    /** The alert posted when building [event] failed: the generic "still live" (or recording) line, no names. */
    fun fallbackEvent(context: Context, live: Boolean = true): Notification = builder(context, CHANNEL_ALERT).setSmallIcon(R.drawable.ic_cast_inline)
        .setContentTitle(context.getString(R.string.app_name))
        .setContentText(context.getString(if (live) R.string.live_keeps_broadcasting else R.string.live_keeps_recording))
        .setContentIntent(open(context, resume = false)).setAutoCancel(true)
        .setVisibility(Notification.VISIBILITY_PUBLIC).setCategory(Notification.CATEGORY_STATUS)
        .also { @Suppress("DEPRECATION") if (Build.VERSION.SDK_INT < 26) {
            it.setPriority(Notification.PRIORITY_HIGH)
            it.setDefaults(Notification.DEFAULT_ALL)
        } }
        .build()

    /** [by] names the poster in the notification extras (diagnostics: watchdog, sticky-restart, app-start). */
    fun interrupted(context: Context, by: String = "app-start", isoOnly: Boolean = false): Notification = alert(context,
        context.getString(if (isoOnly) R.string.live_iso_interrupted_title else R.string.live_interrupted_title),
        context.getString(if (isoOnly) R.string.live_iso_interrupted_text else R.string.live_interrupted_text),
        open(context, resume = true), by)

    /** Session lost and the sign-in refused: nothing sends until they sign in. The tap opens sign-in with the same
     *  destination and returns straight to live ([LiveService.ACTION_SIGN_IN_RESUME]). ISO keeps recording. */
    fun signInNeeded(context: Context): Notification {
        val i = Intent(context, studio.conspect.cast.tv.link.ShellActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            .setAction(LiveService.ACTION_SIGN_IN_RESUME)
        val tap = PendingIntent.getActivity(context, 12, i, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        return alert(context, context.getString(R.string.live_signin_lost_title), context.getString(R.string.live_signin_lost_text), tap)
    }

    /** Why a start or resume did not happen (a permission off, nothing to resume): opens the app, names nothing. */
    fun notStarted(context: Context, why: String): Notification =
        builder(context, CHANNEL_QUIET).setSmallIcon(R.drawable.ic_cast_inline)
            .setContentTitle(context.getString(R.string.live_not_started_title)).setContentText(why)
            .setContentIntent(open(context, resume = false)).setAutoCancel(true)
            .setVisibility(Notification.VISIBILITY_PUBLIC)
            .build()

    fun isoFailed(context: Context, failure: LiveEffect.IsoFailure): Notification {
        if (!failure.storageFull) return isoFailed(context, failure.reason)
        val title = if (failure.terminal) R.string.live_alert_storage_full_recording else R.string.live_alert_storage_full
        val body = if (failure.terminal) R.string.live_alert_storage_full_recording_text else R.string.live_alert_storage_full_text
        return isoFailed(context, context.getString(body), title)
    }

    /** ISO alone failed; live may still be active, so never describe this as a failed live start. */
    fun isoFailed(context: Context, why: String, title: Int = R.string.live_iso_failed_title,
        onlyOnce: Boolean = false): Notification =
        builder(context, CHANNEL_ALERT).setSmallIcon(R.drawable.ic_cast_inline)
            .setOnlyAlertOnce(onlyOnce)
            .setContentTitle(context.getString(title)).setContentText(why)
            .setStyle(Notification.BigTextStyle().bigText(why))
            .setContentIntent(open(context, resume = false)).setAutoCancel(true)
            .setVisibility(Notification.VISIBILITY_PUBLIC).setCategory(Notification.CATEGORY_ERROR)
            .also { @Suppress("DEPRECATION") if (Build.VERSION.SDK_INT < 26) {
                it.setPriority(Notification.PRIORITY_HIGH)
                it.setDefaults(Notification.DEFAULT_ALL)
            } }
            .build()

    private fun alert(context: Context, title: String, text: String, tap: PendingIntent, by: String? = null): Notification =
        builder(context, CHANNEL_ALERT).setSmallIcon(R.drawable.ic_cast_inline)
            .setOnlyAlertOnce(true) // a second poster (sticky restart, app start) updates silently
            .also { b -> by?.let { b.addExtras(android.os.Bundle().apply { putString("conspect.by", it) }) } }
            .setContentTitle(title).setContentText(text)
            .setStyle(Notification.BigTextStyle().bigText(text))
            .setContentIntent(tap).setAutoCancel(true)
            .setVisibility(Notification.VISIBILITY_PUBLIC) // names nothing
            .setCategory(Notification.CATEGORY_ERROR)
            .also { @Suppress("DEPRECATION") if (Build.VERSION.SDK_INT < 26) it.setPriority(Notification.PRIORITY_HIGH) }
            .build()
}

/**
 * What the notifications show. [destination] is the studio's display name (never a host or URL) and appears only in
 * the private version. [live] is false once the user stopped live while the ISO records.
 */
internal data class LiveSummary(val facts: OffScreenFacts, val live: Boolean, val destination: String?,
    val stopPrompt: StopPrompt?, val sinceWallMs: Long, val startedAtMs: Long)
