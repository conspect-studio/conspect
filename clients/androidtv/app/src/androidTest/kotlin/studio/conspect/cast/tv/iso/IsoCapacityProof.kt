package studio.conspect.cast.tv.iso

import android.Manifest.permission.CAMERA
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleCallback
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.LocalIsoRecorder
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.link.ShellActivity
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/** Inject only the capacity response, never fill a filesystem. Exercise actual camera, stop and publication. */
internal class IsoCapacityProof(private val stall: Boolean) {
    private val context = InstrumentationRegistry.getInstrumentation().targetContext
    private val main = Handler(Looper.getMainLooper())
    private val started = AtomicLong(-1)
    private val injected = AtomicLong(-1)
    private val released = CountDownLatch(1)
    private val done = CountDownLatch(1)
    private val stopped = AtomicBoolean()
    private val releasedDuringStall = AtomicBoolean()
    private val visible = AtomicBoolean()

    private fun capacity(): Long {
        val now = SystemClock.elapsedRealtime()
        val start = started.get()
        if (start < 0 || now - start < 4000) return context.noBackupFilesDir.usableSpace
        check(injected.compareAndSet(-1, now))
        if (!stall) return IsoCapacity.STOP_AT
        // The disk worker cannot unblock itself. The controller must stop and release first.
        check(released.await(15, SECONDS))
        releasedDuringStall.set(true)
        return context.noBackupFilesDir.usableSpace
    }

    fun run(camera: String, decode: (File) -> String): String {
        val root = File(context.noBackupFilesDir, "capacity-proof-$stall")
        check(root.mkdir())
        val store = IsoClipStore(root) { file, mic -> IsoClipProbe.inspectForPublication(file, mic) != null }
        val disk = Executors.newSingleThreadExecutor()
        val monitor = ActivityLifecycleMonitorRegistry.getInstance()
        lateinit var controller: IsoController
        var final: IsoState? = null
        val callback = ActivityLifecycleCallback { activity, stage ->
            if (activity is ShellActivity && stage == Stage.PAUSED && visible.getAndSet(false)) controller.foregroundLost()
        }
        try {
            ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
                scenario.onActivity {
                    controller = IsoController({ store }, ::capacity,
                        { mic -> !mic && context.checkSelfPermission(CAMERA) == PERMISSION_GRANTED },
                        SystemClock::elapsedRealtime, disk, { error("unexpected export") }, { main.post(it) }, { main.postDelayed(it, 1000) }
                    ) { options, onStart, finish ->
                        val recorder = LocalIsoRecorder.startFromLocalAction(context, options.cameraId, options.output,
                            options.isForeground, options.microphone, {
                                started.set(SystemClock.elapsedRealtime())
                                onStart()
                            }) { result ->
                            stopped.set(result.finalized && result.releaseConfirmed && result.reason == IsoReason.STOPPED)
                            released.countDown()
                            finish(result)
                        }
                        IsoStop { reason ->
                            if (reason == IsoReason.STOPPED) recorder.stop() else recorder.foregroundLost()
                        }
                    }
                    monitor.addLifecycleCallback(callback)
                    visible.set(true)
                    controller.observe { state ->
                        if (state.outcome != null) { final = state; done.countDown() }
                    }
                    controller.start(camera, false, visible::get)
                }
                check(done.await(60, SECONDS) && visible.get() && stopped.get() && injected.get() >= 0)
                check(releasedDuringStall.get() == stall)
                val state = checkNotNull(final)
                check(!state.active && !state.busy && state.outcome == IsoOutcome.INTERRUPTED)
                val clip = store.list().single()
                check(clip.id == state.clipId && clip.microphone == false)
                check(clip.status == if (stall) IsoClipStore.Status.INTERRUPTED else IsoClipStore.Status.LOW_SPACE)
                val result = decode(store.playbackFile(clip.id))
                check(store.delete(clip.id))
                check(File(root, "iso-clips").delete() && root.delete())
                return result
            }
        } finally {
            monitor.removeLifecycleCallback(callback)
            disk.shutdown()
        }
    }
}
