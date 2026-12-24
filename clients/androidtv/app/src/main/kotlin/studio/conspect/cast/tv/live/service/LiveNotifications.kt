package studio.conspect.cast.tv.live.service

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Build
import studio.conspect.cast.tv.R

/**
 * Notifications for the live service (owner decision, #1070). The persistent one shows the Sending state and the mic,
 * with Mute/Unmute and Stop (Stop confirms in place). Dismissing it (Android 13+ allows that for foreground services)
 * is the user's stop: [deleteIntent] carries [LiveService.ACTION_DISMISSED]. The high-priority channel carries
 * "Broadcast interrupted, tap to resume" and "Sign-in needed to keep sending". No URL, token or engine host in any text.
 */
internal object LiveNotifications {
    const val CHANNEL_LIVE = "live"
    const val CHANNEL_ALERT = "live-alert"
    const val ID_LIVE = 1070
    const val ID_ALERT = 1071

    fun channels(context: Context) {
        if (Build.VERSION.SDK_INT < 26) return
        val nm = context.getSystemService(NotificationManager::class.java) ?: return
        nm.createNotificationChannel(NotificationChannel(CHANNEL_LIVE, context.getString(R.string.live_channel),
            NotificationManager.IMPORTANCE_LOW).apply { setShowBadge(false) })
        nm.createNotificationChannel(NotificationChannel(CHANNEL_ALERT, context.getString(R.string.live_alert_channel),
            NotificationManager.IMPORTANCE_HIGH))
    }

    private fun builder(context: Context, channel: String): Notification.Builder =
        if (Build.VERSION.SDK_INT >= 26) Notification.Builder(context, channel)
        else @Suppress("DEPRECATION") Notification.Builder(context)

    private fun service(context: Context, action: String, code: Int): PendingIntent =
        PendingIntent.getService(context, code, Intent(context, LiveService::class.java).setAction(action),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)

    private fun open(context: Context, resume: Boolean): PendingIntent {
        val i = Intent(context, studio.conspect.cast.tv.link.ShellActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        if (resume) i.action = LiveService.ACTION_RESUME_TAP
        return PendingIntent.getActivity(context, if (resume) 11 else 10, i,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
    }

    fun live(context: Context, s: LiveSummary): Notification {
        val b = builder(context, CHANNEL_LIVE)
            .setSmallIcon(R.drawable.ic_cast_inline)
            .setContentTitle(context.getString(s.title))
            .setContentText(context.getString(s.mic))
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setShowWhen(true).setUsesChronometer(true).setWhen(s.sinceWallMs)
            .setContentIntent(open(context, resume = false))
            .setDeleteIntent(service(context, LiveService.ACTION_DISMISSED, 3))
            .setCategory(Notification.CATEGORY_SERVICE)
            // State, Mute and Stop work on the lock screen; the texts name no engine or organisation.
            .setVisibility(Notification.VISIBILITY_PUBLIC)
        if (s.confirmingStop) {
            b.addAction(Notification.Action.Builder(null, context.getString(R.string.live_stop_confirm),
                service(context, LiveService.ACTION_STOP_CONFIRMED, 4)).build())
            b.addAction(Notification.Action.Builder(null, context.getString(R.string.live_keep_sending),
                service(context, LiveService.ACTION_STOP_CANCEL, 5)).build())
        } else {
            if (s.micWanted) b.addAction(Notification.Action.Builder(null,
                context.getString(if (s.muted) R.string.live_unmute else R.string.live_mute),
                service(context, LiveService.ACTION_TOGGLE_MUTE, 1)).build())
            b.addAction(Notification.Action.Builder(null, context.getString(R.string.live_stop),
                service(context, LiveService.ACTION_STOP_ASK, 2)).build())
        }
        if (Build.VERSION.SDK_INT >= 31) b.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
        return b.build()
    }

    fun interrupted(context: Context): Notification = alert(context, R.string.live_interrupted_title,
        R.string.live_interrupted_text, open(context, resume = true))

    fun signInNeeded(context: Context): Notification = alert(context, R.string.live_signin_title,
        R.string.live_signin_text, open(context, resume = false))

    private fun alert(context: Context, title: Int, text: Int, tap: PendingIntent): Notification =
        builder(context, CHANNEL_ALERT).setSmallIcon(R.drawable.ic_cast_inline)
            .setContentTitle(context.getString(title)).setContentText(context.getString(text))
            .setStyle(Notification.BigTextStyle().bigText(context.getString(text)))
            .setContentIntent(tap).setAutoCancel(true)
            .setCategory(Notification.CATEGORY_ERROR)
            .also { @Suppress("DEPRECATION") if (Build.VERSION.SDK_INT < 26) it.setPriority(Notification.PRIORITY_HIGH) }
            .build()
}

/** What the persistent notification shows; string resources only, so nothing sensitive can reach it. */
internal data class LiveSummary(val title: Int, val mic: Int, val micWanted: Boolean, val muted: Boolean,
    val confirmingStop: Boolean, val sinceWallMs: Long)
