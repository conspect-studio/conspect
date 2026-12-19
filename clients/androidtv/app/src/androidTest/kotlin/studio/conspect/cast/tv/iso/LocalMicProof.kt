package studio.conspect.cast.tv.iso

import android.Manifest.permission.CAMERA
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.media.AudioManager
import android.media.MediaRecorder
import android.os.Bundle
import android.os.SystemClock
import androidx.lifecycle.Lifecycle
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleCallback
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.LocalMicSource
import studio.conspect.cast.tv.link.ShellActivity
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean

/** Only the guarded virtual-mic invocation. Count samples, never inspect values, play or persist. */
internal fun verifyLocalMic() {
    val instrumentation = InstrumentationRegistry.getInstrumentation()
    val context = instrumentation.targetContext
    val manager = checkNotNull(context.getSystemService(AudioManager::class.java))
    val monitor = ActivityLifecycleMonitorRegistry.getInstance()
    val samples = ShortArray(960)
    fun run(pause: Boolean): Long = ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
        val resumed = AtomicBoolean()
        val done = CountDownLatch(1)
        var source: LocalMicSource? = null
        var result: IsoReason? = null
        val callback = ActivityLifecycleCallback { activity, stage ->
            if (activity is ShellActivity && stage == Stage.PAUSED) {
                resumed.set(false)
                source?.foregroundLost()
            }
        }
        monitor.addLifecycleCallback(callback)
        try {
            check(manager.activeRecordingConfigurations.isEmpty())
            scenario.onActivity {
                check(monitor.getLifecycleStageOf(it) == Stage.RESUMED)
                resumed.set(true)
                source = LocalMicSource.startFromLocalAction(context, resumed::get) { reason, released ->
                    if (released) result = reason
                    done.countDown()
                }
            }
            val mic = checkNotNull(source)
            val deadline = SystemClock.elapsedRealtime() + 15_000
            var count = 0L
            var end = 0L
            while (count < 48_000) {
                check(done.count != 0L && SystemClock.elapsedRealtime() < deadline)
                val chunk = mic.poll(samples)
                samples.fill(0)
                if (chunk == null) SystemClock.sleep(5) else {
                    check(chunk.first >= end && chunk.count in 1..960)
                    end = chunk.first + chunk.count
                    count += chunk.count
                }
            }
            check(manager.activeRecordingConfigurations.single().clientAudioSource == MediaRecorder.AudioSource.MIC)
            if (pause) scenario.moveToState(Lifecycle.State.CREATED) else mic.stop()
            check(!mic.allowed() && mic.poll(samples) == null && done.await(10, SECONDS))
            check(result == if (pause) IsoReason.FOREGROUND_LOST else IsoReason.STOPPED)
            if (pause) scenario.moveToState(Lifecycle.State.RESUMED)
            SystemClock.sleep(500)
            check(manager.activeRecordingConfigurations.isEmpty() && mic.poll(samples) == null)
            check(context.checkSelfPermission(CAMERA) != PERMISSION_GRANTED)
            count
        } finally {
            monitor.removeLifecycleCallback(callback)
            source?.stop()
            samples.fill(0)
        }
    }
    val stopped = run(false)
    val paused = run(true)
    instrumentation.sendStatus(2, Bundle().apply { putString("iso_mic", "$stopped,$paused,no-camera,idle") })
}
