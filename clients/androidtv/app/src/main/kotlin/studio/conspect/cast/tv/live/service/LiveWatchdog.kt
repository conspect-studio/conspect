package studio.conspect.cast.tv.live.service

import android.app.Service
import android.content.Intent
import android.os.Binder
import android.os.IBinder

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

    override fun onUnbind(intent: Intent?): Boolean {
        // The same decision as the sticky restart and the app start: a stop by the user (task manager) is recorded as
        // "Stopped by you"; anything else with the intent still persisted is posted as interrupted.
        runCatching { LiveService.checkInterrupted(this, by = "watchdog") }
        stopSelf()
        return false
    }
}
