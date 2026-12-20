package studio.conspect.cast.tv.iso

import android.Manifest.permission.CAMERA
import android.Manifest.permission.RECORD_AUDIO
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.media.MediaMetadataRetriever
import android.os.Build
import android.os.Bundle
import android.os.ParcelFileDescriptor
import androidx.lifecycle.Lifecycle
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleCallback
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.IsoResult
import studio.conspect.cast.tv.iso.camera.LocalIsoRecorder
import studio.conspect.cast.tv.iso.camera.LocalVideoSource
import studio.conspect.cast.tv.link.ShellActivity
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/** Only ci_iso_phone.py's disposable AVD. Backend and full UI run in separate instrumentation invocations. */
@RunWith(AndroidJUnit4::class)
class IsoCameraInstrumentedTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val context = instrumentation.targetContext

    @Test fun syntheticCamera() {
        val args = InstrumentationRegistry.getArguments()
        assumeTrue(args.getString("isoCamera") == "synthetic-ci-avd")
        val audio = when (args.getString("isoAudio")) {
            "off" -> false
            "virtual-mic" -> true
            else -> error("explicit isoAudio required")
        }
        if (Build.VERSION.SDK_INT != 36) error("requires API 36")
        check(Build.HARDWARE == "ranchu" && Build.SUPPORTED_ABIS.first() == "x86_64")
        check(shell("getprop ro.boot.qemu") == "1")
        check(shell("settings get global conspect_iso_test") == "synthetic-ci-avd")
        if (args.containsKey("micOnly")) {
            check(audio && args.getString("micOnly") == "local-pcm")
            check(listOf("isoReverse", "isoDual", "isoUi", "isoCapacity", "isoRecovery").none(args::containsKey))
            check(context.checkSelfPermission(CAMERA) != PERMISSION_GRANTED)
            check(context.checkSelfPermission(RECORD_AUDIO) == PERMISSION_GRANTED)
            return verifyLocalMic()
        }
        val phase = args.getString("isoRecovery")
        val permission = if (audio) "mic" else "camera"
        if (phase == "verify-revoke-$permission") {
            check(listOf("isoReverse", "isoDual", "isoUi", "isoCapacity").none(args::containsKey))
            check((context.checkSelfPermission(CAMERA) == PERMISSION_GRANTED) == audio)
            check(context.checkSelfPermission(RECORD_AUDIO) != PERMISSION_GRANTED)
            val verified = IsoRestartProof(permission).verifyWriter { decode(it, audio) }
            instrumentation.sendStatus(2, Bundle().apply { putString("iso_active", "$permission,denied,$verified") })
            return
        }
        check(context.checkSelfPermission(CAMERA) == PERMISSION_GRANTED)
        check((context.checkSelfPermission(RECORD_AUDIO) == PERMISSION_GRANTED) == audio)
        val manager = checkNotNull(context.getSystemService(CameraManager::class.java))
        val camera = manager.cameraIdList.single { id ->
            manager.getCameraCharacteristics(id)[CameraCharacteristics.LENS_FACING] == CameraCharacteristics.LENS_FACING_BACK
        }
        if (args.containsKey("isoCapacity")) {
            check(!audio && manager.cameraIdList.size == 1 && args.getString("isoCapacity") == "threshold-and-stall")
            check(listOf("isoReverse", "isoDual", "isoUi", "isoRecovery").none(args::containsKey))
            for (stall in listOf(false, true)) {
                val decoded = IsoCapacityProof(stall).run(camera) { decode(it, false) }
                report(if (stall) "STALLED_READ" else "LOW_SPACE", false, decoded)
            }
            return
        }
        if (args.containsKey("isoRecovery")) {
            check(manager.cameraIdList.size == 1)
            check(listOf("isoReverse", "isoDual", "isoUi").none(args::containsKey))
            if (phase == "revoke-$permission") {
                take(camera, audio, IsoReason.STOPPED, active = IsoRestartProof(permission))
                return
            }
            check(!audio)
            val proof = IsoRestartProof()
            when (args.getString("isoRecovery")) {
                "prepare" -> take(camera, false, IsoReason.STOPPED, recovery = proof)
                "verify" -> report("RECOVERED", false, proof.verify { decode(it, false) })
                "kill-writing" -> take(camera, false, IsoReason.STOPPED, active = proof)
                "verify-writing" -> instrumentation.sendStatus(2, Bundle().apply {
                    putString("iso_active", proof.verifyWriter { decode(it, false) })
                })
                else -> error("unknown recovery phase")
            }
            return
        }
        if (args.getString("sharedMux") == "share-only") {
            check(audio && manager.cameraIdList.size == 1)
            check(listOf("isoReverse", "isoDual", "isoUi").none(args::containsKey))
            return shareOnlyProof(camera)
        }
        if (args.getString("sharedMux") == "keep-silent") {
            check(!audio && manager.cameraIdList.size == 1)
            return bothControllerProof(camera, true, Survivor.SILENT) { decode(it, false) }
        }
        if (args.containsKey("sharedMux")) {
            check(audio && manager.cameraIdList.size == 1)
            check(!args.containsKey("isoReverse") && !args.containsKey("isoDual") && !args.containsKey("isoUi"))
            if (args.getString("sharedMux") == "controller") return bothControllerProof(camera) { decode(it, true) }
            if (args.getString("sharedMux") == "handoff") return bothControllerProof(camera, true) { decode(it, true) }
            if (args.getString("sharedMux") == "keep-mic") return bothControllerProof(camera, true, Survivor.MIC) { decode(it, true) }
            if (args.getString("sharedMux") == "keep-video") return bothControllerProof(camera, true, Survivor.VIDEO) { decode(it, true) }
            if (args.getString("sharedMux") == "keep-record_only") return bothControllerProof(camera, true, Survivor.RECORD_ONLY) { decode(it, true) }
            if (args.getString("sharedMux") == "keep-live_only") return bothControllerProof(camera, true, Survivor.LIVE_ONLY) { decode(it, false) }
            check(args.getString("sharedMux") == "local-both")
            return sharedMuxProof(camera) { decode(it, true) }
        }
        if (args.containsKey("isoReverse")) {
            check(!args.containsKey("isoUi") && !args.containsKey("isoDual") && manager.cameraIdList.size == 1)
            check(args.getString("isoReverse") == (if (audio) "stop-mic-iso-first" else "stop-iso-first"))
            IsoDualSink(IsoReverseProof(audio)).use { take(camera, audio, IsoReason.STOPPED, it) }
            return
        }
        if (args.containsKey("isoDual")) {
            check(!audio && !args.containsKey("isoUi") && manager.cameraIdList.size == 1)
            if (args.getString("isoDual") == "video-only") return videoOnly(camera)
            val loss = when (args.getString("isoDual")) {
                "drained-yuv" -> false
                "consumer-loss" -> true
                else -> error("unknown dual journey")
            }
            IsoDualSink(consumerLoss = loss).use { take(camera, false, IsoReason.STOPPED, it) }
            return
        }
        if (args.containsKey("isoUi")) {
            check(!audio && manager.cameraIdList.size == 1)
            val journey = when (args.getString("isoUi")) {
                "record-play-delete" -> IsoUiJourney.Mode.UI_DELETED
                "screen-off" -> IsoUiJourney.Mode.SCREEN_OFF
                "recreate" -> IsoUiJourney.Mode.RECREATED
                else -> error("unknown UI journey")
            }
            val decoded = IsoUiJourney().run(camera, journey, ::shell) { decode(it, false) }
            report(journey.name, false, decoded)
            return
        }
        if (audio) instrumentation.context.assets.open("iso/tone.mp4").use { checkCoverageFixtures(context.cacheDir, it) }
        take(camera, audio, IsoReason.STOPPED)
        // Reopen the same camera after shutdown; pause the actual Activity during the second take.
        if (!audio) take(camera, false, IsoReason.FOREGROUND_LOST)
        if (!audio) take(camera, false, IsoReason.PERMISSION_LOST)
    }

    private fun videoOnly(camera: String) {
        fun noMedia() = listOf(context.noBackupFilesDir, context.filesDir).all { dir ->
            dir.walkTopDown().none { it.extension == "mp4" }
        }
        check(noMedia())
        fun run(pause: Boolean): String = IsoDualSink(videoOnly = true).use { sink ->
            ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
                val resumed = AtomicBoolean(false)
                val started = CountDownLatch(1)
                val closed = CountDownLatch(1)
                val reason = AtomicReference<IsoReason>()
                var source: LocalVideoSource? = null
                val monitor = ActivityLifecycleMonitorRegistry.getInstance()
                val callback = ActivityLifecycleCallback { activity, stage ->
                    if (activity is ShellActivity && stage == Stage.PAUSED) {
                        resumed.set(false)
                        source?.foregroundLost()
                    }
                }
                monitor.addLifecycleCallback(callback)
                try {
                    scenario.reviewOnlyCamera {
                        check(monitor.getLifecycleStageOf(it) == Stage.RESUMED)
                        check(context.checkSelfPermission(RECORD_AUDIO) != PERMISSION_GRANTED)
                        resumed.set(true)
                        source = LocalVideoSource.startFromLocalAction(context, camera, resumed::get, sink.begin(),
                            started::countDown) { result -> reason.set(result); closed.countDown() }
                    }
                    check(started.await(30, SECONDS))
                    sink.awaitFrames()
                    check(noMedia() && reason.get() == null && context.checkSelfPermission(RECORD_AUDIO) != PERMISSION_GRANTED)
                    if (pause) {
                        scenario.moveToState(Lifecycle.State.CREATED)
                        check(!resumed.get())
                        sink.awaitDetached()
                    } else sink.detach()
                    check(closed.await(10, SECONDS))
                    check(reason.get() == if (pause) IsoReason.FOREGROUND_LOST else IsoReason.STOPPED)
                    if (pause) {
                        scenario.moveToState(Lifecycle.State.RESUMED)
                        android.os.SystemClock.sleep(500)
                        sink.assertGate(false)
                    }
                    check(noMedia() && context.checkSelfPermission(RECORD_AUDIO) != PERMISSION_GRANTED)
                    sink.sourceCounters()
                } finally {
                    monitor.removeLifecycleCallback(callback)
                    source?.let { it.stop(); check(closed.await(10, SECONDS)) }
                }
            }
        }
        val stopped = run(false)
        val paused = run(true)
        instrumentation.sendStatus(2, Bundle().apply {
            putString("iso_source", "$stopped,no-file,no-mic,closed")
            putString("iso_source_pause", "$paused,no-file,no-mic,resumed-idle")
        })
    }

    private fun shell(command: String): String = ParcelFileDescriptor.AutoCloseInputStream(
        instrumentation.uiAutomation.executeShellCommand(command),
    ).bufferedReader().use { it.readText().trim() }

    private fun take(camera: String, audio: Boolean, expected: IsoReason, dual: IsoDualSink? = null,
                     recovery: IsoRestartProof? = null, active: IsoRestartProof? = null) {
        val file = active?.reserveWriter() ?: File.createTempFile("iso-test-", ".mp4", context.noBackupFilesDir)
        try {
            ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
                val resumed = AtomicBoolean(false)
                val started = CountDownLatch(1)
                val finished = CountDownLatch(1)
                val result = AtomicReference<IsoResult>()
                var recorder: LocalIsoRecorder? = null
                val monitor = ActivityLifecycleMonitorRegistry.getInstance()
                val callback = ActivityLifecycleCallback { activity, stage ->
                    if (activity is ShellActivity && stage == Stage.PAUSED) {
                        resumed.set(false)
                        recorder?.foregroundLost()
                    }
                }
                monitor.addLifecycleCallback(callback)
                try {
                    scenario.onActivity {
                        check(monitor.getLifecycleStageOf(it) == Stage.RESUMED)
                        resumed.set(true)
                        val complete = { final: IsoResult -> result.set(final); finished.countDown(); started.countDown() }
                        recorder = if (dual == null) {
                            LocalIsoRecorder.startFromLocalAction(
                                context, camera, file, resumed::get, microphone = audio, preview = null,
                                onStarted = started::countDown, onFinished = complete,
                            )
                        } else {
                            LocalIsoRecorder.startFromLocalAction(
                                context, camera, file, resumed::get, live = dual.begin(), microphone = audio,
                                onStarted = started::countDown, onFinished = complete,
                            )
                        }
                    }
                    check(started.await(30, SECONDS) && result.get() == null) { "start: ${result.get()?.reason}" }
                    active?.killWriter(file, finished) { resumed.get() && result.get() == null }
                    dual?.awaitFrames()
                    if (dual?.reverse == null) dual?.detach()
                    check(!finished.await(4, SECONDS)) { "premature stop: ${result.get()?.reason}" }
                    if (dual?.reverse == null) dual?.beforeStop()
                    else {
                        dual.reverse.stopIso(checkNotNull(recorder), file) { decode(it, audio) }
                        check(result.get() == null && resumed.get())
                    }
                    if (expected == IsoReason.STOPPED) scenario.onActivity {
                        if (dual?.reverse != null) dual.assertGate(true)
                        checkNotNull(recorder).stop()
                        if (dual?.reverse != null) dual.assertGate(false)
                    }
                    else if (expected == IsoReason.PERMISSION_LOST) scenario.onActivity {
                        // Inject a previously observed denial with permission currently granted.
                        // This is not the separate OS revoke/process-death exercise.
                        check(resumed.get() && context.checkSelfPermission(android.Manifest.permission.CAMERA) ==
                            android.content.pm.PackageManager.PERMISSION_GRANTED)
                        checkNotNull(recorder).permissionLost()
                        checkNotNull(recorder).stop() // A later clean stop must not win.
                    } else scenario.moveToState(Lifecycle.State.CREATED)
                    check(finished.await(30, SECONDS)) { "camera did not close" }
                    val final = result.get()
                    check(final.reason == expected && final.finalized && final.releaseConfirmed && final.output == file) { "stop: ${final.reason}" }
                    if (expected == IsoReason.FOREGROUND_LOST) check(!resumed.get())
                } finally {
                    monitor.removeLifecycleCallback(callback)
                    recorder?.let { if (result.get() == null) { it.cancel(); finished.await(30, SECONDS) } }
                }
            }
            if (recovery != null) {
                val decoded = decode(file, false)
                recovery.prepare(file)
                report("PENDING", false, decoded)
            } else if (expected == IsoReason.PERMISSION_LOST) report("LATCHED_DENIAL", audio, decode(file, audio))
            else if (dual == null) report(expected.name, audio, decode(file, audio))
            else if (dual.reverse != null) report(if (audio) "ISO_MIC_FIRST" else "ISO_FIRST", audio, dual.verifyReverseClosed(file))
            else report(if (dual.consumerLoss) "CONSUMER_LOST" else "DUAL_DETACHED", false, dual.verify(file))
        } finally {
            check(file.delete())
        }
    }

    private fun report(reason: String, audio: Boolean, decoded: String) {
        instrumentation.sendStatus(2, Bundle().apply { putString("iso_result", "$reason,$audio,$decoded") })
    }

    private fun decode(file: File, audio: Boolean): String {
        val info = checkNotNull(IsoClipProbe.inspect(file, audio)) { "invalid private MP4" }
        check(info.width == 1280 && info.height == 720 && info.hasAudio == audio && info.durationUs >= 1_000_000)
        check(IsoClipProbe.inspect(file, !audio) == null)
        val decoder = MediaMetadataRetriever()
        try {
            file.inputStream().use { decoder.setDataSource(it.fd) }
            val frame = checkNotNull(decoder.getFrameAtTime(info.durationUs / 2, MediaMetadataRetriever.OPTION_CLOSEST))
            try {
                check(setOf(frame.width, frame.height) == setOf(720, 1280))
                return "${info.durationUs},${frame.width}x${frame.height}"
            } finally {
                frame.recycle()
            }
        } finally {
            decoder.release()
        }
    }
}
