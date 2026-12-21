package studio.conspect.cast.tv.link

import android.Manifest.permission.CAMERA
import android.Manifest.permission.RECORD_AUDIO
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager.PERMISSION_DENIED
import android.net.ConnectivityManager
import android.os.Build
import android.os.Bundle
import android.os.ParcelFileDescriptor
import android.provider.Settings
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assume.assumeTrue
import org.junit.Test

/** Separate operator-only lab run. No device identifier, key material or signature in the result. */
class LabKeyProof {
    private val runner = InstrumentationRegistry.getInstrumentation()
    private val app = runner.targetContext

    @Test fun hardwareLevelOnIsolatedDevice() {
        val args = InstrumentationRegistry.getArguments()
        assumeTrue(args.containsKey("labKey"))
        check(args.getString("labKey") == "disposable-offline-b721d8a9" && !args.containsKey("offlineKey"))
        check(Build.VERSION.SDK_INT == 36)
        check(conditions().permitsProbe())
        val level = DisposableKeyExercise().exercise()
        val after = conditions()
        check(after.permitsProbe())
        runner.sendStatus(2, Bundle().apply {
            putString("lab_key", "b721d8a9,$level,opaque,verified,changed-rejected,deleted,stale-rejected")
        })
        check(after.hardwareReported(level)) { "No recognized hardware security level reported" }
    }

    @Suppress("DEPRECATION") // Require no visible network, not just no default route, at both checks.
    private fun conditions(): LabKeyConditions {
        val network = checkNotNull(app.getSystemService(ConnectivityManager::class.java))
        val command = runner.uiAutomation.executeShellCommand("getprop ro.boot.qemu")
        val qemu = ParcelFileDescriptor.AutoCloseInputStream(command).bufferedReader().use { it.readText().trim() }
        return LabKeyConditions(
            explicit = InstrumentationRegistry.getArguments().getString("labKey") == "disposable-offline-b721d8a9",
            debug = app.applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0,
            api36 = Build.VERSION.SDK_INT == 36,
            arm64 = Build.SUPPORTED_ABIS.firstOrNull() == "arm64-v8a",
            nonEmulated = qemu in listOf("", "0") && Build.HARDWARE !in listOf("ranchu", "goldfish", "cuttlefish"),
            airplane = Settings.Global.getInt(app.contentResolver, Settings.Global.AIRPLANE_MODE_ON, -1) == 1,
            disconnected = network.activeNetwork == null && network.allNetworks.isEmpty(),
            cameraDenied = app.checkSelfPermission(CAMERA) == PERMISSION_DENIED,
            micDenied = app.checkSelfPermission(RECORD_AUDIO) == PERMISSION_DENIED,
        )
    }
}
