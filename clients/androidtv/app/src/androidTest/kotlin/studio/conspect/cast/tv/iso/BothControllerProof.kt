package studio.conspect.cast.tv.iso

import android.os.Bundle
import android.os.SystemClock
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleCallback
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.link.ShellActivity
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean

/** Disposable synthetic backend run. Never activate sharing from a release screen. */
internal fun bothControllerProof(camera: String, decode: (File) -> String) {
    val ins = InstrumentationRegistry.getInstrumentation()
    val context = ins.targetContext
    val controller = IsoController.get(context)
    val monitor = ActivityLifecycleMonitorRegistry.getInstance()
    val foreground = AtomicBoolean()
    val recording = CountDownLatch(1)
    val closed = CountDownLatch(1)
    var saved: IsoState? = null
    val callback = ActivityLifecycleCallback { activity, stage ->
        if (activity is ShellActivity && stage == Stage.PAUSED) {
            foreground.set(false)
            controller.foregroundLost()
        }
    }
    IsoDualSink(videoOnly = true).use { sink ->
        ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
            val capture = LocalBothCapture(context, sink.begin())
            monitor.addLifecycleCallback(callback)
            var remove: (() -> Unit)? = null
            try {
                scenario.onActivity {
                    check(!controller.busy && monitor.getLifecycleStageOf(it) == Stage.RESUMED)
                    foreground.set(true)
                    controller.startBoth(camera, foreground::get, capture)
                    remove = controller.observe { state ->
                        if (state.recording) recording.countDown()
                        if (!state.busy) { saved = state; closed.countDown() }
                    }
                }
                check(recording.await(30, SECONDS))
                var live = 0L
                val pcm = ShortArray(960)
                val deadline = SystemClock.elapsedRealtime() + 15_000
                while (live < 48_000) {
                    check(closed.count > 0 && SystemClock.elapsedRealtime() < deadline)
                    live += capture.poll(pcm)?.count ?: 0
                    pcm.fill(0)
                    SystemClock.sleep(3)
                }
                sink.awaitFrames()
                capture.stopLiveMic()
                sink.detach()
                val boundary = capture.orderedSamples
                val timeout = SystemClock.elapsedRealtime() + 15_000
                while (capture.orderedSamples - boundary < 96_000) {
                    check(!capture.micAllowed() && capture.poll(pcm) == null)
                    check(closed.count > 0 && SystemClock.elapsedRealtime() < timeout)
                    SystemClock.sleep(5)
                }
                sink.beforeStop()
                val counters = sink.sourceCounters()
                scenario.onActivity { check(controller.freshFreeBytes() != null); controller.stop() }
                check(closed.await(60, SECONDS))
                val result = checkNotNull(saved)
                check(result.outcome == IsoOutcome.SAVED)
                val id = checkNotNull(result.clipId)
                val verified = CountDownLatch(1)
                var decoded: String? = null
                scenario.onActivity {
                    controller.library({ store ->
                        val clip = store.list().single { it.id == id }
                        check(clip.microphone == true && clip.status == IsoClipStore.Status.COMPLETE)
                        check(store.timing(id) != null)
                        val picture = decode(store.playbackFile(id))
                        check(store.delete(id))
                        picture
                    }) { decoded = it.getOrNull(); verified.countDown() }
                }
                check(verified.await(30, SECONDS))
                val total = capture.orderedSamples
                ins.sendStatus(2, Bundle().apply {
                    putString("iso_result", "BOTH_SAVED,true,${checkNotNull(decoded)}")
                    putString("iso_both", "$counters,$live,$total,${total - boundary}")
                })
            } finally {
                foreground.set(false)
                monitor.removeLifecycleCallback(callback)
                ins.runOnMainSync { if (remove != null) controller.foregroundLost() }
                if (remove != null) check(closed.await(60, SECONDS))
                ins.runOnMainSync { remove?.invoke() }
            }
        }
    }
}
