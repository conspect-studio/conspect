package studio.conspect.cast.tv.live.service

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.os.BatteryManager
import android.os.Build
import android.os.PowerManager
import android.os.StatFs

/** Reads the platform facts [Readiness] judges. No network, no prompt: a read only. */
internal object ReadinessProbe {
    private const val PREFS = "live-readiness"
    private const val MAKER_DONE = "maker_done"

    fun facts(context: Context, wantCamera: Boolean, wantMic: Boolean, wantIso: Boolean): Facts {
        fun granted(p: String) = Build.VERSION.SDK_INT < 23 || context.checkSelfPermission(p) == PackageManager.PERMISSION_GRANTED
        val pm = context.getSystemService(PowerManager::class.java)
        val cm = context.getSystemService(ConnectivityManager::class.java)
        val battery = context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
        val level = battery?.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) ?: -1
        val scale = battery?.getIntExtra(BatteryManager.EXTRA_SCALE, 100) ?: 100
        val status = battery?.getIntExtra(BatteryManager.EXTRA_STATUS, -1) ?: -1
        val free = runCatching { StatFs(context.filesDir.absolutePath).availableBytes }.getOrDefault(Long.MAX_VALUE)
        return Facts(
            wantCamera = wantCamera, wantMic = wantMic, wantIso = wantIso,
            camera = granted(Manifest.permission.CAMERA),
            mic = granted(Manifest.permission.RECORD_AUDIO),
            notifications = if (Build.VERSION.SDK_INT >= 33) granted(Manifest.permission.POST_NOTIFICATIONS) else null,
            batteryExempt = Build.VERSION.SDK_INT < 23 || pm?.isIgnoringBatteryOptimizations(context.packageName) == true,
            dataSaverBlocks = Build.VERSION.SDK_INT >= 24 &&
                cm?.restrictBackgroundStatus == ConnectivityManager.RESTRICT_BACKGROUND_STATUS_ENABLED,
            backgroundDataOff = null,
            manufacturer = Build.MANUFACTURER.orEmpty(),
            batteryPercent = if (level >= 0 && scale > 0) level * 100 / scale else 100,
            charging = status == BatteryManager.BATTERY_STATUS_CHARGING || status == BatteryManager.BATTERY_STATUS_FULL,
            freeBytes = free,
            makerDone = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getBoolean(MAKER_DONE, false),
        )
    }

    /** "Mark as done" on the maker-battery row: Android cannot read the OEM setting, so the user's word is kept. */
    fun markMakerDone(context: Context) {
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().putBoolean(MAKER_DONE, true).apply()
    }

    /** Shown once: the first readiness check and the first leave while live. */
    fun takeShownOnce(context: Context, key: String): Boolean {
        val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        if (prefs.getBoolean("once_$key", false)) return false
        prefs.edit().putBoolean("once_$key", true).apply()
        return true
    }
}
