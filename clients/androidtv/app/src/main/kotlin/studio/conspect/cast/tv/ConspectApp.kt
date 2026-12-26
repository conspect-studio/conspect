package studio.conspect.cast.tv

import android.app.Application
import androidx.media3.common.util.Log
import androidx.media3.common.util.UnstableApi
import com.google.android.gms.cast.tv.CastReceiverContext

@UnstableApi
class ConspectApp : Application() {
    override fun onCreate() {
        super.onCreate()
        // The live watchdog's own process (":watchdog") runs none of the app's start work: no Cast receiver, and above
        // all no checkInterrupted, which would take a broadcast that is still live for an interrupted one.
        if (processSuffix() == ":watchdog") return
        // Media3 logs failing URLs and stack traces; a URL here holds the cast token (ADR-0114 5.8).
        Log.setLogLevel(Log.LOG_LEVEL_OFF)
        Log.setLogStackTraces(false)
        // The phone/tablet shell must start where Google Play services is missing or too old; Cast Connect is a TV
        // feature. Initialise exactly as before, but a failure here no longer kills the process (the TV path, where
        // the receiver is provided by the platform, is unchanged).
        runCatching { CastReceiverContext.initInstance(this) }
        // A live broadcast that the system killed: offer "Broadcast interrupted, tap to resume" (#1070). Holds no
        // credential; never starts capture by itself.
        runCatching { studio.conspect.cast.tv.live.service.LiveService.checkInterrupted(this) }
    }

    private fun processSuffix(): String {
        val name = if (android.os.Build.VERSION.SDK_INT >= 28) getProcessName() else runCatching {
            java.io.File("/proc/self/cmdline").readText().trim('\u0000', ' ')
        }.getOrDefault(packageName)
        return name.removePrefix(packageName)
    }
}
