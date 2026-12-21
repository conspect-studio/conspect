package studio.conspect.cast.tv.iso

import android.os.Bundle
import android.os.SystemClock
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleCallback
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import studio.conspect.cast.tv.iso.library.exportVerified
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.iso.ui.ActiveCapture
import studio.conspect.cast.tv.iso.ui.ActiveCaptureView
import studio.conspect.cast.tv.iso.ui.ActiveCapture.Stop
import studio.conspect.cast.tv.link.ShellActivity
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean

internal enum class Survivor { MIC, VIDEO, RECORD_ONLY, SILENT, LIVE_ONLY }

/** Disposable synthetic backend run. Never activate sharing from a release screen. */
internal fun bothControllerProof(camera: String, isoFirst: Boolean = false, survivor: Survivor? = null, decode: (File) -> String) {
    require(isoFirst || survivor == null)
    val ins = InstrumentationRegistry.getInstrumentation()
    val context = ins.targetContext
    val controller = IsoController.get(context)
    val monitor = ActivityLifecycleMonitorRegistry.getInstance()
    val foreground = AtomicBoolean()
    val recording = CountDownLatch(1)
    val closed = CountDownLatch(1)
    val published = CountDownLatch(1)
    val videoWithoutMic = CountDownLatch(1)
    var publishedId: String? = null
    var saved: IsoState? = null
    val callback = ActivityLifecycleCallback { activity, stage ->
        if (activity is ShellActivity && stage == Stage.PAUSED) {
            foreground.set(false)
            controller.foregroundLost()
        }
    }
    IsoDualSink(videoOnly = true).use { sink ->
        ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
            val recordOnly = survivor == Survivor.RECORD_ONLY
            val liveOnly = survivor == Survivor.LIVE_ONLY
            val micSurvives = survivor == Survivor.MIC || liveOnly
            val silent = survivor == Survivor.SILENT || liveOnly
            val video = sink.begin()
            lateinit var capture: SecondaryAudio
            lateinit var controls: BothControls
            lateinit var active: ActiveCapture
            var panel: ActiveCaptureView? = null
            fun stop(action: Stop) {
                lateinit var before: ActiveCapture.Display
                scenario.onActivity { before = checkNotNull(panel).display }
                scenario.clickVisible(when (action) {
                    Stop.MIC -> "Stop live mic"
                    Stop.VIDEO -> "Stop live video"
                    Stop.SHARING -> "Stop sharing"
                    Stop.RECORDING -> "Stop recording and save"
                    Stop.ALL -> "Stop all"
                })
                scenario.onActivity {
                    val after = checkNotNull(panel).display
                    check(action !in after.stops)
                    check(after.destination == "Test only · Local sink")
                    check(!active.press(before, action))
                }
            }
            monitor.addLifecycleCallback(callback)
            var remove: (() -> Unit)? = null
            try {
                scenario.reviewBoth(record = !silent, share = !recordOnly && survivor != Survivor.SILENT) { host, choice ->
                    check(!controller.busy && monitor.getLifecycleStageOf(host) == Stage.RESUMED)
                    val action = LocalBothAction(context, camera, video, recordMicrophone = choice.recordMic,
                        shareMicrophone = choice.shareMic)
                    foreground.set(true)
                    val submission = checkNotNull(action.submit(foreground::get))
                    capture = submission.audio
                    controls = submission.controls
                    active = ActiveCapture(choice, "Test only · Local sink", controls)
                    check(action.submit(foreground::get) == null)
                    panel = ActiveCaptureView(host, active, controller, capture, choice.recordMic, "Rear camera")
                    remove = controller.observe { state ->
                        checkNotNull(panel).render()
                        if (state.recording) recording.countDown()
                        if (state.busy && state.active && state.outcome == IsoOutcome.SAVED) {
                            publishedId = state.clipId
                            if (!state.microphone) videoWithoutMic.countDown()
                            published.countDown()
                        }
                        if (!state.busy) { saved = state; closed.countDown() }
                    }
                }
                check(recording.await(30, SECONDS))
                var live = 0L
                val pcm = ShortArray(960)
                val deadline = SystemClock.elapsedRealtime() + 15_000
                while (survivor != Survivor.SILENT && (if (recordOnly) capture.orderedSamples else live) < 48_000) {
                    check(closed.count > 0 && SystemClock.elapsedRealtime() < deadline)
                    if (recordOnly) check(!capture.micAllowed() && capture.poll(pcm) == null)
                    live += capture.poll(pcm)?.count ?: 0
                    pcm.fill(0)
                    SystemClock.sleep(3)
                }
                sink.awaitFrames()
                // A virtual microphone may be silent; absence and a measured zero differ.
                scenario.onActivity {
                    if (silent) check(!controller.state.microphone && controller.latestPeak() == null)
                    else check(checkNotNull(controller.latestPeak()) in 0..32768)
                    if (recordOnly || survivor == Survivor.SILENT) check(capture.livePeak() == null)
                    else check(checkNotNull(capture.livePeak()) in 0..32768)
                }
                val evidence: String
                var stall: String? = null
                var afterPcm: String? = null
                var afterVideo: String? = null
                if (isoFirst) {
                    when (survivor) {
                        Survivor.MIC, Survivor.LIVE_ONLY -> { stop(Stop.VIDEO); sink.awaitDetached() }
                        Survivor.VIDEO -> stop(Stop.MIC)
                        Survivor.RECORD_ONLY -> check(!capture.micAllowed() && capture.poll(pcm) == null && live == 0L)
                        Survivor.SILENT -> SystemClock.sleep(1500)
                        null -> Unit
                    }
                    stop(Stop.RECORDING)
                    scenario.onActivity {
                        check(controller.latestPeak() == null)
                    }
                    check(published.await(60, SECONDS) && publishedId != null)
                    if (recordOnly || survivor == Survivor.VIDEO) check(videoWithoutMic.await(5, SECONDS))
                    val frozen = capture.orderedSamples
                    // Do not credit a decoder backlog that was already submitted before publication.
                    val initial = if (micSurvives) 0 else sink.submittedCount()
                    var after = 0L
                    var boundary = -1L
                    var lastEnd = -1L
                    val timeout = SystemClock.elapsedRealtime() + 15_000
                    while (((survivor == null || micSurvives) && after < 48_000) ||
                        (!micSurvives && sink.decodedCount() - initial < 5)) {
                        check(closed.count > 0 && SystemClock.elapsedRealtime() < timeout)
                        sink.assertGate(!micSurvives)
                        if (survivor == Survivor.VIDEO || recordOnly) check(!capture.micAllowed())
                        capture.poll(pcm)?.let { chunk ->
                            check(survivor == null || micSurvives)
                            check(chunk.first >= lastEnd && chunk.count in 1..pcm.size)
                            lastEnd = chunk.first + chunk.count
                            // The latest slot may predate publication. Discard it and count only later offers.
                            if (boundary < 0) boundary = lastEnd else after += chunk.count
                        }
                        pcm.fill(0)
                        SystemClock.sleep(3)
                    }
                    if (survivor == null || micSurvives) {
                        check(boundary > live && boundary >= frozen && lastEnd - boundary >= after)
                        afterPcm = "$boundary,$lastEnd"
                    }
                    if (survivor == null) {
                        check(checkNotNull(capture.livePeak()) in 0..32768)
                        val together = sink.decodedCount()
                        stop(Stop.MIC)
                        check(capture.livePeak() == null)
                        check(videoWithoutMic.await(5, SECONDS))
                        val videoOnly = sink.submittedCount()
                        while (sink.decodedCount() - videoOnly < 5) {
                            check(!capture.micAllowed() && capture.poll(pcm) == null)
                            check(SystemClock.elapsedRealtime() < timeout)
                            SystemClock.sleep(5)
                        }
                        val finalCount = sink.decodedCount()
                        afterVideo = "$initial,$together,$videoOnly,$finalCount"
                        evidence = "$live,$frozen,$after,${together - initial},${finalCount - videoOnly}"
                    } else {
                        val frames = if (micSurvives) {
                            check(checkNotNull(capture.livePeak()) in 0..32768)
                            sink.sourceCounters() // Require the previously detached video route to remain quiet.
                            0
                        } else {
                            check(!capture.micAllowed() && capture.poll(pcm) == null && capture.livePeak() == null && after == 0L)
                            val finalCount = sink.decodedCount()
                            afterVideo = "$initial,$finalCount"
                            finalCount - initial
                        }
                        evidence = "$live,$frozen,$after,$frames"
                    }
                    check(capture.orderedSamples == frozen)
                    stop(Stop.ALL)
                } else {
                    // Leave the secondary PCM slot unread while the ordered AAC writer advances.
                    // Compare absolute sample indexes, not just wall time or a nonempty buffer.
                    fun nextChunk(): studio.conspect.cast.tv.iso.camera.MicChunk {
                        val until = SystemClock.elapsedRealtime() + 5_000
                        while (closed.count > 0 && SystemClock.elapsedRealtime() < until) {
                            capture.poll(pcm)?.let { pcm.fill(0); return it }
                            SystemClock.sleep(3)
                        }
                        error("Secondary microphone did not advance")
                    }
                    val previous = nextChunk().let { it.first + it.count }
                    val before = capture.orderedSamples
                    val start = SystemClock.elapsedRealtime()
                    while (SystemClock.elapsedRealtime() - start < 2_000 ||
                        capture.orderedSamples - maxOf(before, previous) < 96_000 + pcm.size) {
                        check(closed.count > 0 && capture.micAllowed() && SystemClock.elapsedRealtime() - start < 15_000)
                        SystemClock.sleep(10)
                    }
                    val advanced = capture.orderedSamples
                    val elapsed = SystemClock.elapsedRealtime() - start
                    val resumed = nextChunk()
                    val end = resumed.first + resumed.count
                    check(resumed.first - previous >= 96_000 && end >= advanced)
                    stall = "$elapsed,$previous,$before,$advanced,${resumed.first},$end"
                    stop(Stop.SHARING)
                    sink.awaitDetached()
                    val boundary = capture.orderedSamples
                    val timeout = SystemClock.elapsedRealtime() + 15_000
                    while (capture.orderedSamples - boundary < 96_000) {
                        check(!capture.micAllowed() && capture.poll(pcm) == null)
                        check(closed.count > 0 && SystemClock.elapsedRealtime() < timeout)
                        SystemClock.sleep(5)
                    }
                    sink.beforeStop()
                    val counters = sink.sourceCounters()
                    scenario.onActivity {
                        check(controller.freshFreeBytes() != null)
                        check(checkNotNull(controller.latestPeak()) in 0..32768)
                    }
                    stop(Stop.RECORDING)
                    scenario.onActivity {
                        check(!controls.stopRecording())
                        check(controller.latestPeak() == null)
                    }
                    check(closed.await(60, SECONDS))
                    val total = capture.orderedSamples
                    evidence = "$counters,$live,$total,${total - boundary}"
                }
                check(closed.await(60, SECONDS))
                check(!capture.micAllowed() && capture.poll(pcm) == null)
                check(capture.livePeak() == null)
                sink.assertGate(false)
                // A closed admission gate alone does not establish Camera2 sequence retirement.
                // Keep earlier detach baselines intact for video-first and sharing-first stops.
                if (isoFirst && !micSurvives) sink.awaitDetached()
                val result = checkNotNull(saved)
                check(result.outcome == IsoOutcome.SAVED)
                val id = checkNotNull(result.clipId)
                if (isoFirst) check(id == publishedId)
                val verified = CountDownLatch(1)
                var decoded: String? = null
                scenario.onActivity {
                    controller.library({ store ->
                        val clip = store.list().single { it.id == id }
                        check(clip.microphone == !silent && clip.status == IsoClipStore.Status.COMPLETE)
                        check(store.timing(id) != null)
                        val original = store.playbackFile(id)
                        val picture = decode(original)
                        val expected = copyDigest(original)
                        // Private disposable test sink, not a picker or provider claim.
                        val copy = File.createTempFile("both-copy-", ".mp4", context.noBackupFilesDir)
                        try {
                            store.exportVerified(clip, !silent) { copy.outputStream() }
                            check(copy.length() == clip.bytes && expected.contentEquals(copyDigest(copy)))
                            check(store.delete(id))
                            check(!original.exists() && store.timing(id) == null)
                            check(expected.contentEquals(copyDigest(copy)) && decode(copy) == picture)
                            picture
                        } finally {
                            check(copy.delete())
                        }
                    }) { decoded = it.getOrNull(); verified.countDown() }
                }
                check(verified.await(30, SECONDS))
                sink.sourceCounters() // No new raw or accepted frames through retained-copy verification.
                ins.sendStatus(2, Bundle().apply {
                    val tag = survivor?.let { "KEEP_${it.name}" } ?: if (isoFirst) "BOTH_ISO_FIRST" else "BOTH_SAVED"
                    putString("iso_result", "$tag,${!silent},${checkNotNull(decoded)}")
                    stall?.let { putString("iso_pcm_stall", it) }
                    afterPcm?.let { putString("iso_after_pcm", it) }
                    afterVideo?.let { putString("iso_after_video", it) }
                    putString(if (survivor != null) "iso_survivor" else if (isoFirst) "iso_handoff" else "iso_both", evidence)
                })
            } finally {
                foreground.set(false)
                monitor.removeLifecycleCallback(callback)
                ins.runOnMainSync { if (remove != null) controller.foregroundLost() }
                if (remove != null) check(closed.await(60, SECONDS))
                ins.runOnMainSync { remove?.invoke(); panel?.close() }
            }
        }
    }
}
