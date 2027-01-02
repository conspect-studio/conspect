package studio.conspect.cast.tv.live.service

import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.Binder
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.SystemClock

/**
 * "Broadcast interrupted, tap to resume" within seconds of the app process dying while live, without opening the app
 * (#1070). Runs in its own process (":watchdog"). [LiveService] binds it while live and unbinds after a stop has
 * cleared the persisted intent. Android drops the binding when the live process dies (low-memory kill, crash, ANR
 * kill), and [onUnbind] runs here. If the intent is still persisted, nobody stopped the broadcast: post the alert
 * (sound and vibration on the alert channel) at once.
 *
 * Not covered by any design: a force stop or "Stop" from Android's task manager (every process of the app dies; the
 * next launch says "Stopped by you"), the watchdog process killed together with the live one, and the phone off.
 * The sticky restart and the next app start remain as fallbacks; all post the same notification id.
 */
class LiveWatchdog : Service() {
    override fun onBind(intent: Intent?): IBinder = Binder()

    /**
     * The live process died. Race: the system may not have recorded the exit reason yet, and a user's "Stop" must not
     * be announced as an interruption. Wait for the record up to [DECIDE_MS] (well inside the 5 s alert budget), then
     * decide; with no record, announce (the safe side: a user who is off air is told). Keep watching until
     * [CORRECT_MS]: if the record then says the user stopped it, withdraw the alert and record "Stopped by you".
     */
    override fun onUnbind(intent: Intent?): Boolean {
        val binding = bindingFrom(intent) ?: return false
        val current = runCatching { LiveIntentStore(LiveService.intentFile(this)).load() }.getOrNull()
        if (current == null || !binding.matches(current)) return false
        val t = HandlerThread("live-watchdog").apply { start() }
        val h = Handler(t.looper)
        val t0 = SystemClock.elapsedRealtime()
        android.util.Log.i(LiveService.ALERT_TAG, "watchdog unbound")
        lateinit var poll: Runnable
        var announced = false
        poll = Runnable {
            val exit = runCatching { LiveService.recordedExit(this, binding.startedAtMs) }.getOrNull()
            val step = WatchdogStep.next(announced, exit, SystemClock.elapsedRealtime() - t0)
            when (step) {
                WatchdogStep.WAIT -> {}
                WatchdogStep.ANNOUNCE, WatchdogStep.ANNOUNCE_AND_END -> {
                    announced = runCatching { LiveService.restoreWatchdog(this, binding, exit ?: ExitKind.OTHER) }.getOrDefault(false)
                    if (!announced) { t.quitSafely(); return@Runnable }
                }
                WatchdogStep.CORRECT -> runCatching { LiveService.correctToStoppedByYou(this, binding) }
                WatchdogStep.END -> {}
            }
            if (step.ends) { t.quitSafely(); stopSelf() } else h.postDelayed(poll, POLL_MS)
        }
        h.post(poll)
        return false
    }

    companion object {
        private const val POLL_MS = 250L
        private const val ACTION_PREFIX = "studio.conspect.cast.tv.live.WATCHDOG:"

        // Android matches bindings by filter, not extras. Keep both fields in the filter for onUnbind.
        internal fun bindIntent(context: Context, binding: WatchdogBinding): Intent =
            Intent(context, LiveWatchdog::class.java).setAction("$ACTION_PREFIX${binding.id}:${binding.startedAtMs}")

        internal fun bindingFrom(intent: Intent?): WatchdogBinding? {
            val action = intent?.action?.takeIf { it.startsWith(ACTION_PREFIX) } ?: return null
            val parts = action.removePrefix(ACTION_PREFIX).split(':', limit = 2)
            val start = parts.getOrNull(1)?.toLongOrNull() ?: return null
            return parts[0].takeIf { it.isNotBlank() }?.let { WatchdogBinding(it, start) }
        }
    }
}

/** The watchdog's decision per poll (pure; see [LiveWatchdog.onUnbind]). */
internal enum class WatchdogStep(val ends: Boolean) {
    WAIT(false), ANNOUNCE(false), ANNOUNCE_AND_END(true), CORRECT(true), END(true);

    companion object {
        const val DECIDE_MS = 1_500L
        const val CORRECT_MS = 10_000L

        fun next(announced: Boolean, exit: ExitKind?, waitedMs: Long): WatchdogStep = when {
            // Not yet told anyone: decide as soon as the exit is recorded, or announce after DECIDE_MS without it.
            !announced && exit != null -> ANNOUNCE_AND_END
            !announced && waitedMs >= DECIDE_MS -> if (waitedMs >= CORRECT_MS) ANNOUNCE_AND_END else ANNOUNCE
            !announced -> WAIT
            // Announced without a record: a late USER_REQUESTED record corrects it; any other record, or time, ends.
            exit == ExitKind.USER_REQUESTED -> CORRECT
            exit != null || waitedMs >= CORRECT_MS -> END
            else -> WAIT
        }
    }
}
