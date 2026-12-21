package studio.conspect.cast.tv.iso

import android.media.AudioManager
import android.media.MediaRecorder
import android.os.Bundle
import android.os.SystemClock
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleCallback
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.LocalMicSource
import studio.conspect.cast.tv.iso.camera.LocalVideoSource
import studio.conspect.cast.tv.link.ShellActivity
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean

/** Disposable synthetic sources to local consumers only. Never open a recording writer. */
internal fun shareOnlyProof(camera: String) {
    val ins = InstrumentationRegistry.getInstrumentation()
    val app = ins.targetContext
    val manager = checkNotNull(app.getSystemService(AudioManager::class.java))
    val monitor = ActivityLifecycleMonitorRegistry.getInstance()
    fun noFile() {
        val library = app.noBackupFilesDir.resolve("iso-clips")
        check(!library.exists() || library.list()?.isEmpty() == true)
        for (dir in listOf(app.noBackupFilesDir, app.filesDir)) {
            check(dir.walkTopDown().onFail { _, error -> throw error }.none { it.extension in listOf("mp4", "m4a") })
        }
    }
    fun run(videoFirst: Boolean): String = IsoDualSink(videoOnly = true).use { sink ->
        ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
            val visible = AtomicBoolean()
            val opened = CountDownLatch(1)
            val cameraDone = CountDownLatch(1)
            val micDone = CountDownLatch(1)
            var video: LocalVideoSource? = null
            var audio: LocalMicSource? = null
            var cameraReason: IsoReason? = null
            var micReason: IsoReason? = null
            val pcm = ShortArray(960)
            val callback = ActivityLifecycleCallback { activity, stage ->
                if (activity is ShellActivity && stage == Stage.PAUSED) {
                    visible.set(false)
                    audio?.foregroundLost()
                    video?.foregroundLost()
                }
            }
            monitor.addLifecycleCallback(callback)
            try {
                noFile()
                check(manager.activeRecordingConfigurations.isEmpty())
                scenario.reviewShareOnly { host ->
                    check(monitor.getLifecycleStageOf(host) == Stage.RESUMED)
                    visible.set(true)
                    video = LocalVideoSource.startFromLocalAction(app, camera, visible::get, sink.begin(), opened::countDown) {
                        cameraReason = it
                        cameraDone.countDown()
                    }
                    audio = LocalMicSource.startFromLocalAction(app, visible::get) { cause, released ->
                        if (released) micReason = cause
                        micDone.countDown()
                    }
                }
                check(opened.await(30, SECONDS))
                val mic = checkNotNull(audio)
                var end = 0L
                fun collect(videoOpen: Boolean): Long {
                    val until = SystemClock.elapsedRealtime() + 15_000
                    var count = 0L
                    while (count < 48_000) {
                        check(SystemClock.elapsedRealtime() < until && mic.allowed() && visible.get())
                        sink.assertGate(videoOpen)
                        val chunk = mic.poll(pcm)
                        pcm.fill(0)
                        if (chunk == null) SystemClock.sleep(3) else {
                            check(chunk.first >= end && chunk.count in 1..pcm.size)
                            end = chunk.first + chunk.count
                            count += chunk.count
                        }
                    }
                    check(manager.activeRecordingConfigurations.single().clientAudioSource == MediaRecorder.AudioSource.MIC)
                    return count
                }
                fun stopMic() {
                    mic.stop()
                    check(!mic.allowed() && mic.poll(pcm) == null)
                    check(micDone.await(10, SECONDS) && micReason == IsoReason.STOPPED)
                }
                fun stopVideo() {
                    sink.detach()
                    check(cameraDone.await(10, SECONDS) && cameraReason == IsoReason.STOPPED)
                }
                sink.awaitFrames()
                val before = collect(true)
                noFile()
                var after = 0L
                var frames = 0
                var submitted = 0
                var decoded = 0
                if (videoFirst) {
                    stopVideo()
                    // Discard the single slot that could predate confirmed camera closure.
                    mic.poll(pcm)?.let { end = it.first + it.count }
                    pcm.fill(0)
                    after = collect(false)
                    stopMic()
                } else {
                    stopMic()
                    // A decoder may still have output pending from before confirmed mic shutdown.
                    submitted = sink.submittedCount()
                    val until = SystemClock.elapsedRealtime() + 15_000
                    while (sink.decodedCount() - submitted < 5) {
                        check(SystemClock.elapsedRealtime() < until && mic.poll(pcm) == null)
                        SystemClock.sleep(5)
                    }
                    decoded = sink.decodedCount()
                    frames = decoded - submitted
                    stopVideo()
                }
                noFile()
                check(manager.activeRecordingConfigurations.isEmpty() && mic.poll(pcm) == null)
                "$before,$after,${sink.sourceCounters()},$frames,$submitted,$decoded,no-file,idle"
            } finally {
                visible.set(false)
                monitor.removeLifecycleCallback(callback)
                pcm.fill(0)
                audio?.stop()
                video?.stop()
                if (audio != null) check(micDone.await(10, SECONDS))
                if (video != null) check(cameraDone.await(10, SECONDS))
            }
        }
    }
    val first = run(true)
    val second = run(false)
    ins.sendStatus(2, Bundle().apply {
        putString("share_video_first", first)
        putString("share_mic_first", second)
    })
}
