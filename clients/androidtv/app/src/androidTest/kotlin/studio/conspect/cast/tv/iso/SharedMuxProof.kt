package studio.conspect.cast.tv.iso

import android.os.Bundle
import android.os.SystemClock
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleCallback
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import studio.conspect.cast.tv.iso.camera.*
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.link.ShellActivity
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread

internal fun sharedMuxProof(camera: String, decode: (File) -> String) {
    val ins = InstrumentationRegistry.getInstrumentation()
    fun stage(name: String) = ins.sendStatus(2, Bundle().apply { putString("iso_mux_stage", name) })
    stage("open")
    val context = ins.targetContext
    val monitor = ActivityLifecycleMonitorRegistry.getInstance()
    val directory = File(context.noBackupFilesDir, "mux-${SystemClock.elapsedRealtimeNanos()}")
    check(directory.mkdir())
    try {
        fun open() = IsoClipStore(directory) { file, mic -> IsoClipProbe.inspectForPublication(file, mic) != null }
        val store = open()
        val take = store.reserveShared(IsoCapacity.HEADROOM * 2)
        val video = take.video
        val audio = take.audio
        val active = AtomicBoolean()
        val ready = CountDownLatch(1)
        val closed = CountDownLatch(1)
        val idle = CountDownLatch(1)
        val end = AtomicBoolean()
        var recorder: LocalIsoRecorder? = null
        var mic: LocalMicSource? = null
        var final: IsoResult? = null
        var micReleased = false
        var worker: Thread? = null
        var liveSamples = 0L
        var after = 0L
        var total = 0L
        var packets = 0
        var counters = ""
        val enough = CountDownLatch(1)
        val detached = AtomicBoolean()
        val continued = CountDownLatch(1)
        var error: Throwable? = null
        var timing = ""
        val callback = ActivityLifecycleCallback { activity, stage ->
            if (activity is ShellActivity && stage == Stage.PAUSED) {
                active.set(false)
                mic?.foregroundLost()
                recorder?.foregroundLost()
            }
        }
        IsoDualSink(videoOnly = true).use { sink ->
            ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
                monitor.addLifecycleCallback(callback)
                try {
                    val adapter = sink.begin()
                    val encoder = SharedAac.open(audio)
                    try {
                        scenario.onActivity {
                            check(monitor.getLifecycleStageOf(it) == Stage.RESUMED)
                            active.set(true)
                            recorder = LocalIsoRecorder.startFromLocalAction(context, camera, video, active::get, adapter,
                                onStarted = { ready.countDown() }) { final = it; closed.countDown() }
                        }
                        check(ready.await(30, SECONDS))
                        stage("camera")
                        scenario.onActivity {
                            check(active.get())
                            mic = LocalMicSource.startBothFromLocalAction(context, active::get) { reason, released ->
                                micReleased = released && reason == IsoReason.STOPPED
                                idle.countDown()
                            }
                        }
                        val source = checkNotNull(mic)
                        worker = thread(name = "shared-proof") {
                            val pcm = ShortArray(960)
                            try {
                                var boundary = -1L
                                while (!end.get()) {
                                    if (!encoder.feed(source)) SystemClock.sleep(3)
                                    if (detached.get()) {
                                        check(!source.allowed() && source.poll(pcm) == null)
                                        if (boundary < 0) boundary = encoder.count
                                        after = encoder.count - boundary
                                        if (after >= 96_000) continued.countDown()
                                    } else {
                                        liveSamples += source.poll(pcm)?.count ?: 0
                                        pcm.fill(0)
                                        if (liveSamples >= 48_000 && encoder.packets >= 30) enough.countDown()
                                    }
                                }
                                source.stopIso()
                                check(source.isoReason == IsoReason.STOPPED)
                                encoder.finish()
                                packets = encoder.packets
                                total = encoder.count
                            } catch (failure: Throwable) { error = failure }
                            finally { pcm.fill(0) }
                        }
                        sink.awaitFrames()
                        check(enough.await(15, SECONDS))
                        stage("both")
                        source.stopLive()
                        sink.detach()
                        detached.set(true)
                        check(continued.await(15, SECONDS))
                        stage("continued")
                        sink.beforeStop()
                        counters = sink.sourceCounters()
                        end.set(true)
                        checkNotNull(recorder).stop()
                        check(closed.await(30, SECONDS) && idle.await(10, SECONDS))
                    } finally {
                        end.set(true)
                        worker?.join(10_000)
                        if (worker?.isAlive != true) {
                            timing = "${encoder.maxErrorUs},${encoder.gapsUs}"
                            encoder.close()
                            if (error != null) ins.sendStatus(2, Bundle().apply { putString("iso_codec_clock", timing) })
                        }
                    }
                    check(worker?.isAlive == false && error == null && micReleased)
                } finally {
                    monitor.removeLifecycleCallback(callback)
                    mic?.stop()
                    recorder?.let { it.stop(); check(closed.await(30, SECONDS)) }
                }
            }
        }
        val result = checkNotNull(final)
        check(result.finalized && result.releaseConfirmed && result.reason == IsoReason.STOPPED)
        val videoNs = checkNotNull(result.clock).startElapsedNs
        val audioNs = checkNotNull(mic).startElapsedNs
        stage("released")
        try {
            store.joinShared(take, IsoCapacity.HEADROOM) { v, a, output -> muxSharedTake(v, a, output, videoNs, audioNs) }
        } catch (failure: Exception) {
            val line = failure.stackTrace.firstOrNull { it.fileName == "SharedMux.kt" }?.lineNumber ?: 0
            val duration = IsoClipProbe.inspect(video, false)?.durationUs ?: 0
            ins.sendStatus(2, Bundle().apply {
                putString("iso_mux_fault", "$line,$duration,$total,$packets,${(audioNs - videoNs) / 1000}")
                putString("iso_codec_clock", timing)
            })
            throw failure
        }
        stage("muxed")
        check(IsoClipProbe.inspect(video, false) != null && audio.length() > 0)
        val reopened = open()
        val clip = reopened.recover().single()
        check(clip.id == take.id && clip.microphone == true && clip.status == IsoClipStore.Status.RECOVERED)
        check(!video.exists() && !audio.exists() && reopened.recover().isEmpty())
        val decoded = decode(reopened.playbackFile(clip.id))
        check(reopened.delete(clip.id) && reopened.list().isEmpty())
        ins.sendStatus(2, Bundle().apply {
            putString("iso_result", "SHARED_MUX,true,$decoded")
            putString("iso_codec_clock", timing)
            putString("iso_mux", "$counters,$liveSamples,$total,$after,$packets,${(audioNs - videoNs) / 1000}")
        })
    } finally {
        check(directory.deleteRecursively())
    }
}
