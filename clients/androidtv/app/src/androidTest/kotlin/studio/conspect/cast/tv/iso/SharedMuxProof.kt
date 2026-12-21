package studio.conspect.cast.tv.iso

import android.media.MediaMetadataRetriever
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

private fun storedRotation(file: File): Int {
    val reader = MediaMetadataRetriever()
    try {
        file.inputStream().use { reader.setDataSource(it.fd) }
        val angle = checkNotNull(reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_VIDEO_ROTATION)).toInt()
        check(angle in listOf(0, 90, 180, 270))
        return angle
    } finally {
        reader.release()
    }
}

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
        val encoded = CountDownLatch(1)
        var recorder: LocalIsoRecorder? = null
        var mic: LocalMicSource? = null
        var final: IsoResult? = null
        var micReleased = false
        var writer: SharedWriter? = null
        var written: SharedWriter.Result? = null
        var liveSamples = 0L
        var after = 0L
        var total = 0L
        var packets = 0
        var counters = ""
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
                    try {
                        scenario.onActivity {
                            check(monitor.getLifecycleStageOf(it) == Stage.RESUMED)
                            active.set(true)
                            recorder = LocalIsoRecorder.startFromLocalAction(context, camera, video, active::get, adapter,
                                onStartRequested = {
                                    if (active.get()) {
                                        mic = LocalMicSource.startBothFromLocalAction(context, active::get) { reason, released ->
                                            micReleased = released && reason == IsoReason.STOPPED
                                            idle.countDown()
                                        }
                                        writer = SharedWriter.start(checkNotNull(mic), audio) { written = it; encoded.countDown() }
                                    }
                                }, onStarted = { ready.countDown() }) { final = it; closed.countDown(); ready.countDown() }
                        }
                        check(ready.await(30, SECONDS))
                        stage("camera")
                        val source = checkNotNull(mic)
                        val activeWriter = checkNotNull(writer)
                        val pcm = ShortArray(960)
                        val deadline = SystemClock.elapsedRealtime() + 15_000
                        while (liveSamples < 48_000 || activeWriter.packets < 30) {
                            check(encoded.count > 0 && SystemClock.elapsedRealtime() < deadline)
                            liveSamples += source.poll(pcm)?.count ?: 0
                            pcm.fill(0)
                            SystemClock.sleep(3)
                        }
                        sink.awaitFrames()
                        stage("both")
                        source.stopLive()
                        sink.detach()
                        val boundary = activeWriter.samples
                        val timeout = SystemClock.elapsedRealtime() + 15_000
                        while (after < 96_000) {
                            check(encoded.count > 0 && SystemClock.elapsedRealtime() < timeout)
                            check(!source.allowed() && source.poll(pcm) == null)
                            after = activeWriter.samples - boundary
                            SystemClock.sleep(3)
                        }
                        stage("continued")
                        sink.beforeStop()
                        counters = sink.sourceCounters()
                        val sealed = checkNotNull(activeWriter.stop())
                        checkNotNull(recorder).stop()
                        check(closed.await(30, SECONDS) && idle.await(10, SECONDS))
                        check(encoded.await(15, SECONDS))
                        val result = checkNotNull(written)
                        timing = "${result.maxErrorUs},${result.gapsUs}"
                        total = result.samples
                        packets = result.packets
                        check(result.complete && total == sealed && micReleased)
                    } finally {
                        writer?.let {
                            if (encoded.count != 0L) it.abort()
                            check(encoded.await(15, SECONDS))
                            written?.takeUnless { it.complete }?.let { failed ->
                                ins.sendStatus(2, Bundle().apply {
                                    putString("iso_codec_clock", "${failed.maxErrorUs},${failed.gapsUs}")
                                })
                            }
                        }
                    }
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
            store.joinShared(take, IsoCapacity.HEADROOM) { v, a, output -> muxSharedTake(v, a, output, videoNs, audioNs, packets) }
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
        // Recovery retires the silent input. Packet counts alone cannot detect a lost display matrix.
        val originalRotation = storedRotation(video)
        val reopened = open()
        val clip = reopened.recover().single()
        check(clip.id == take.id && clip.microphone == true && clip.status == IsoClipStore.Status.RECOVERED)
        check(!video.exists() && !audio.exists() && reopened.recover().isEmpty())
        val recovered = reopened.playbackFile(clip.id)
        check(storedRotation(recovered) == originalRotation) { "Shared ISO rotation changed during audio mux or recovery" }
        val decoded = decode(recovered)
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
