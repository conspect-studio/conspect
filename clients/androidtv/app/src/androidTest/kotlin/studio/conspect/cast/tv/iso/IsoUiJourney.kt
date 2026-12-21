package studio.conspect.cast.tv.iso

import android.app.Activity
import android.graphics.Rect
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.MediaMetadataRetriever
import android.net.ConnectivityManager
import android.os.Bundle
import android.os.PowerManager
import android.os.SystemClock
import android.provider.Settings
import android.view.TextureView
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager.LayoutParams.FLAG_SECURE
import android.view.inspector.WindowInspector
import android.widget.Button
import android.widget.ImageView
import android.widget.TextView
import androidx.annotation.RequiresApi
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.ui.PlayerView
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import studio.conspect.cast.tv.R
import studio.conspect.cast.tv.iso.library.IsoLibraryActivity
import studio.conspect.cast.tv.iso.library.duration
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.iso.store.PresentationAudit
import studio.conspect.cast.tv.iso.ui.IsoActivity
import studio.conspect.cast.tv.link.ShellActivity
import java.io.File
import java.security.DigestInputStream
import java.security.MessageDigest
import java.util.Locale
import java.util.concurrent.FutureTask

/** Synthetic AVD only. Exercise the real system picker. No media or private names leave the AVD. */
@RequiresApi(36)
@androidx.annotation.OptIn(UnstableApi::class)
internal class IsoUiJourney {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val context = instrumentation.targetContext
    private val monitor = ActivityLifecycleMonitorRegistry.getInstance()

    enum class Mode { UI_DELETED, SCREEN_OFF, RECREATED }

    fun run(camera: String, mode: Mode, shell: (String) -> String, decode: (File) -> String): String {
        if (mode == Mode.RECREATED) {
            // Only after syntheticCamera verifies the marked disposable API 36 AVD.
            // Airplane mode alone may leave Wi-Fi enabled. Do not restore connectivity.
            shell("cmd connectivity airplane-mode enable")
            shell("svc wifi disable")
            val deadline = SystemClock.elapsedRealtime() + 15_000
            while (!offline() && SystemClock.elapsedRealtime() < deadline) SystemClock.sleep(100)
        }
        if (mode != Mode.SCREEN_OFF) {
            check(offline())
            stage("offline-start")
        }
        stage("shell")
        val store = IsoClipStore(context.noBackupFilesDir) { file, mic -> IsoClipProbe.inspect(file, mic) != null }
        check(store.list().isEmpty() && store.incompleteIds().isEmpty())
        ActivityScenario.launch(ShellActivity::class.java).use {
            await(ShellActivity::class.java) { _, views -> views.clickLabel(context.getString(R.string.offline_entry_label)) }
            stage("setup")
            await(IsoActivity::class.java) { _, views ->
                views.has("Microphone off") && views.clickLabel("Preview camera")
            }
            stage("preview")
            var firstTimestamp = 0L
            var displayTurn = -1
            await(IsoActivity::class.java) { activity, views ->
                val texture = views.filterIsInstance<TextureView>().singleOrNull()
                val timestamp = texture?.surfaceTexture?.timestamp ?: 0L
                if (firstTimestamp == 0L) firstTimestamp = timestamp
                displayTurn = texture?.display?.rotation ?: return@await false
                activity.secure() && timestamp > firstTimestamp && views.has("Ready to record") &&
                    views.has("Mic off   ·   No audio track") && views.clickLabel("Start recording")
            }
            stage("record")
            await(IsoActivity::class.java) { activity, views ->
                val label = views.filterIsInstance<TextView>().singleOrNull { it.text.toString() == "●  Recording" }
                    ?: return@await false
                activity.secure() && label.getGlobalVisibleRect(Rect()) && views.filterIsInstance<TextView>().any { view ->
                    val timer = view.text.toString()
                    view.parent === label.parent && view.getGlobalVisibleRect(Rect()) &&
                        timer.matches(Regex("00:00:[0-5][0-9]")) && timer.takeLast(2).toInt() >= 4
                }
            }
            when (mode) {
                Mode.SCREEN_OFF -> return interruptBySleep(store, shell, decode)
                Mode.RECREATED -> return interruptByRecreation(store, decode)
                Mode.UI_DELETED -> {
                    check(offline())
                    stage("offline-record")
                    await(IsoActivity::class.java) { _, views ->
                        views.has("●  Recording") && views.clickLabel("Stop recording")
                    }
                }
            }
            stage("save")
            await(IsoActivity::class.java) { _, views -> views.has("Recording saved") }
            stage("decode")
            val clip = store.list().single()
            val file = store.playbackFile(clip.id)
            val decoded = decode(file)
            stage("timing")
            val timing = checkNotNull(store.timing(clip.id))
            check(timing.clipId == clip.id && timing.cameraId == camera && timing.fps > 0)
            val sensor = timing.sensor
            val media = timing.media
            check(sensor.workerDurationNs > 0)
            // Compare only intervals, never absolute timestamps across different clock domains.
            val sensorUs = sensor.spanNs / 1000
            val mediaUs = media.lastUs - media.firstUs
            val durationUs = decoded.substringBefore(',').toLong()
            check(sensor.frames >= 2 && media.frames >= 2 && sensor.regressions == 0L && media.regressions == 0L)
            // Allow encoder startup and drain, and the final sample duration, on the short synthetic take.
            check(listOf(sensorUs, mediaUs).all { it >= 1_000_000 && kotlin.math.abs(it - durationUs) <= 1_000_000 })
            // AAPT normalizes whitespace in iso_library_metadata. Format the compiled resource,
            // using the same container duration as the library (not the video track duration).
            val length = MediaMetadataRetriever().use { reader ->
                file.inputStream().use { reader.setDataSource(it.fd) }
                // Independent of recordingRotation: compare the MP4 matrix with the stable AVD display.
                val info = checkNotNull(context.getSystemService(CameraManager::class.java)).getCameraCharacteristics(camera)
                val sensor = checkNotNull(info[CameraCharacteristics.SENSOR_ORIENTATION])
                val angle = checkNotNull(reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_VIDEO_ROTATION)).toInt()
                check(displayTurn in 0..3 && angle in listOf(0, 90, 180, 270))
                val natural = when (info[CameraCharacteristics.LENS_FACING]) {
                    CameraCharacteristics.LENS_FACING_BACK -> (angle + 90 * displayTurn) % 360
                    CameraCharacteristics.LENS_FACING_FRONT -> (angle + 360 - 90 * displayTurn) % 360
                    else -> angle
                }
                check(natural == sensor) { "ISO file orientation differs from capture display" }
                duration(checkNotNull(reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_DURATION)).toLong() * 1000)
            }
            stage("library")
            await(IsoActivity::class.java) { _, views -> views.clickLabel("View recordings") }
            await(IsoLibraryActivity::class.java) { _, views -> views.singleOrNull { it.tag == clip.id }?.click() == true }
            stage("detail")
            await(IsoLibraryActivity::class.java) { _, views ->
                views.has(context.getString(R.string.iso_library_silent)) && views.filterIsInstance<PlayerView>().size == 1
            }
            stage("play")
            await(IsoLibraryActivity::class.java) { activity, views ->
                views.clickLabel(activity.getString(R.string.iso_library_metadata, activity.getString(R.string.iso_library_play), length))
            }
            stage("render")
            // The app removes the sibling poster only on Media3's first rendered frame. Require progress too.
            await(IsoLibraryActivity::class.java) { _, views ->
                val surface = views.filterIsInstance<PlayerView>().singleOrNull() ?: return@await false
                surface.player != null && surface.rendered()
            }
            stage("progress")
            lateinit var playing: Player
            await(IsoLibraryActivity::class.java) { _, views ->
                val surface = views.filterIsInstance<PlayerView>().singleOrNull() ?: return@await false
                val player = surface.player ?: return@await false
                if (!player.isPlaying || player.currentPosition < 250 || !surface.rendered()) return@await false
                playing = player
                views.clickLabel(context.getString(R.string.iso_library_pause))
            }
            stage("pause")
            val playLabel = context.getString(R.string.iso_library_metadata, context.getString(R.string.iso_library_play), length)
            await(IsoLibraryActivity::class.java) { _, views ->
                // Buffering, suppression, player replacement or natural EOF is not a pause.
                val surface = views.filterIsInstance<PlayerView>().singleOrNull() ?: return@await false
                surface.player === playing && !playing.isPlaying && !playing.playWhenReady &&
                    playing.playbackState == Player.STATE_READY && playing.currentPosition >= 250 &&
                    surface.rendered() && views.has(playLabel)
            }
            val export = context.getString(R.string.iso_library_export)
            val title = context.getString(R.string.iso_library_take, clip.id.take(8).uppercase(Locale.ROOT))
            fun awaitReloadedDetail(previous: Activity? = null) = await(IsoLibraryActivity::class.java) { activity, views ->
                if (previous != null && (activity === previous || !previous.isDestroyed ||
                        !previous.isChangingConfigurations)) return@await false
                val surface = views.filterIsInstance<PlayerView>().singleOrNull() ?: return@await false
                views.has(title) && views.has(export) && views.has(playLabel) &&
                    views.has(context.getString(R.string.iso_library_silent)) && surface.player == null &&
                    !surface.rendered() && !IsoController.get(context.applicationContext).state.active
            }
            // Exercise paused detail restoration before leaving for the external picker.
            val before = fingerprint(file)
            lateinit var pausedDetail: Activity
            await(IsoLibraryActivity::class.java) { activity, views ->
                if (views.filterIsInstance<PlayerView>().singleOrNull()?.player !== playing) return@await false
                pausedDetail = activity
                activity.recreate()
                true
            }
            awaitReloadedDetail(pausedDetail)
            check(store.list().single() == clip && store.timing(clip.id) == timing)
            check(before.contentEquals(fingerprint(store.playbackFile(clip.id))))
            stage("destination")
            val picker = IsoDocumentPicker(clip.id, file)
            stage("export")
            await(IsoLibraryActivity::class.java) { _, views -> views.clickLabel(export) }
            stage("picker")
            picker.cancel()
            stage("cancel")
            awaitReloadedDetail()
            check(store.list().single() == clip)
            picker.requireNoCopy()
            stage("retry")
            await(IsoLibraryActivity::class.java) { _, views -> views.clickLabel(export) }
            stage("save-copy")
            picker.save()
            stage("verify-copy")
            awaitReloadedDetail()
            check(store.list().single() == clip)
            val copy = picker.readVerifiedCopy()
            val audit = PresentationAudit()
            try {
                stage("decode-copy")
                check(decode(copy) == decoded)
                comparePresentation(file, copy, audit)
                check(audit.snapshot() == media)
            } finally {
                check(copy.delete())
            }
            stage("delete")
            await(IsoLibraryActivity::class.java) { _, views -> views.clickLabel(context.getString(R.string.iso_library_delete)) }
            stage("confirm")
            check(file.isFile && store.timing(clip.id) == timing)
            await(IsoLibraryActivity::class.java, dialog = true) { _, views ->
                views.clickLabel(context.getString(R.string.iso_library_permanent))
            }
            stage("empty")
            await(IsoLibraryActivity::class.java) { _, views -> views.has(context.getString(R.string.iso_library_empty)) }
            check(!file.exists() && store.list().isEmpty() && store.incompleteIds().isEmpty())
            stage("timing-deleted")
            // Looking up an unpublished clip alone could mask an orphaned sidecar or staging file.
            val directory = checkNotNull(file.parentFile)
            check(store.timing(clip.id) == null && (!directory.exists() || directory.list()?.isEmpty() == true))
            stage("retained-copy")
            check(picker.readVerifiedCopy().delete())
            check(offline())
            stage("offline-result")
            instrumentation.sendStatus(2, Bundle().apply {
                putString("iso_timing", listOf(sensor.frames, sensorUs, sensor.gaps, sensor.regressions,
                    media.frames, mediaUs, media.gaps, media.regressions,
                    audit.snapshot().frames, audit.minDeltaUs, audit.maxDeltaUs).joinToString(","))
            })
            // The exported copy lives only on the disposable AVD until teardown.
            return decoded
        }
    }

    private fun comparePresentation(original: File, copy: File, audit: PresentationAudit) {
        fun withVideo(file: File, inspect: (MediaExtractor) -> Unit) {
            val reader = MediaExtractor()
            try {
                file.inputStream().use { reader.setDataSource(it.fd) }
                check(reader.trackCount == 1 && reader.getTrackFormat(0).getString(MediaFormat.KEY_MIME) == "video/avc")
                reader.selectTrack(0)
                inspect(reader)
            } finally {
                reader.release()
            }
        }
        withVideo(original) { source ->
            withVideo(copy) { exported ->
                var more: Boolean
                do {
                    audit.compare(source.sampleTime, exported.sampleTime)
                    more = source.advance()
                    check(exported.advance() == more)
                } while (more)
            }
        }
    }

    @Suppress("DEPRECATION") // Point-in-time check for non-default networks too; no identities retained.
    private fun offline(): Boolean {
        val network = checkNotNull(context.getSystemService(ConnectivityManager::class.java))
        return Settings.Global.getInt(context.contentResolver, Settings.Global.AIRPLANE_MODE_ON, -1) == 1 &&
            network.activeNetwork == null && network.allNetworks.isEmpty()
    }

    private fun interruptByRecreation(store: IsoClipStore, decode: (File) -> String): String {
        check(store.list().isEmpty())
        check(offline())
        stage("offline-record")
        val controller = IsoController.get(context.applicationContext)
        lateinit var original: Activity
        stage("recreate")
        await(IsoActivity::class.java) { activity, views ->
            check(controller.state.active && views.has("●  Recording"))
            original = activity
            activity.recreate()
            true
        }
        lateinit var replacement: Activity
        await(IsoActivity::class.java) { activity, _ ->
            replacement = activity
            activity !== original && original.isDestroyed && original.isChangingConfigurations
        }
        stage("replaced")
        fun stopped() = await(IsoActivity::class.java) { activity, views ->
            activity === replacement && views.has("Recording stopped") && views.none { it is TextureView } &&
                !controller.state.active
        }
        stopped()
        val clip = store.list().single()
        check(clip.status == IsoClipStore.Status.INTERRUPTED && clip.microphone == false)
        val file = store.playbackFile(clip.id)
        val bytes = fingerprint(file)
        stage("interrupted")
        val decoded = decode(file)
        SystemClock.sleep(2000)
        stopped()
        check(store.list() == listOf(clip) && store.incompleteIds().isEmpty() && bytes.contentEquals(fingerprint(file)))
        check(offline())
        stage("offline-result")
        check(store.delete(clip.id))
        stage("unchanged")
        return decoded
    }

    private fun interruptBySleep(store: IsoClipStore, shell: (String) -> String, decode: (File) -> String): String {
        val power = checkNotNull(context.getSystemService(PowerManager::class.java))
        check(power.isInteractive && store.list().isEmpty())
        stage("sleep")
        val (clip, beforeWake) = try {
            shell("input keyevent KEYCODE_SLEEP")
            val deadline = SystemClock.elapsedRealtime() + 15_000
            while (power.isInteractive && SystemClock.elapsedRealtime() < deadline) SystemClock.sleep(50)
            check(!power.isInteractive)
            stage("noninteractive")
            while (store.list().isEmpty() && SystemClock.elapsedRealtime() < deadline) SystemClock.sleep(100)
            val interrupted = store.list().single()
            check(interrupted.status == IsoClipStore.Status.INTERRUPTED && interrupted.microphone == false)
            val digest = fingerprint(store.playbackFile(interrupted.id))
            check(!power.isInteractive && store.incompleteIds().isEmpty())
            stage("interrupted")
            interrupted to digest
        } finally {
            shell("input keyevent KEYCODE_WAKEUP")
            shell("wm dismiss-keyguard") // disposable CI AVD with no credential only
        }
        stage("wake")
        fun stopped() = await(IsoActivity::class.java) { _, views ->
            power.isInteractive && views.has("Recording stopped") && views.none { it is TextureView } &&
                !IsoController.get(context.applicationContext).state.active
        }
        stopped()
        val file = store.playbackFile(clip.id)
        val decoded = decode(file)
        SystemClock.sleep(2000)
        stopped()
        check(store.list() == listOf(clip) && store.incompleteIds().isEmpty() && beforeWake.contentEquals(fingerprint(file)))
        stage("unchanged")
        check(store.delete(clip.id)) // Leave the disposable library empty for permission-loss testing.
        return decoded
    }

    private fun fingerprint(file: File): ByteArray {
        val digest = MessageDigest.getInstance("SHA-256")
        DigestInputStream(file.inputStream(), digest).use { input ->
            val buffer = ByteArray(32 * 1024)
            while (input.read(buffer) != -1) Unit
        }
        return digest.digest()
    }

    // Only fixed stage names and successful aggregate proof leave the device.
    private fun stage(name: String) = instrumentation.sendStatus(2, Bundle().apply { putString("iso_stage", name) })

    private fun Activity.secure() = window.attributes.flags and FLAG_SECURE != 0
    private fun PlayerView.rendered(): Boolean {
        val container = parent as ViewGroup
        val poster = (0 until container.childCount).map { container.getChildAt(it) }.filterIsInstance<ImageView>().single()
        return poster.visibility == View.GONE
    }
    private fun List<View>.has(label: String) = any { it is TextView && it.text.toString() == label }
    private fun List<View>.clickLabel(label: String) = filterIsInstance<Button>().singleOrNull {
        it.text.toString() == label
    }?.click() == true

    private fun View.click(): Boolean {
        if (!isEnabled || !isClickable || !isLaidOut) return false
        val box = Rect(0, 0, width, height)
        if (requestRectangleOnScreen(box, true)) return false
        if (!getGlobalVisibleRect(box) || box.isEmpty) return false
        return performClick()
    }

    private fun View.visibleTree(out: MutableList<View>) {
        if (!isShown) return
        out.add(this)
        if (this is ViewGroup) for (i in 0 until childCount) getChildAt(i).visibleTree(out)
    }

    private fun await(type: Class<out Activity>, dialog: Boolean = false, action: (Activity, List<View>) -> Boolean) {
        val deadline = SystemClock.elapsedRealtime() + 25_000
        while (SystemClock.elapsedRealtime() < deadline) {
            // Propagate assertion failures on the instrumentation thread, not as an app process crash.
            val step = FutureTask {
                val activity = monitor.getActivitiesInStage(Stage.RESUMED).singleOrNull() ?: return@FutureTask false
                if (!type.isInstance(activity)) return@FutureTask false
                val root = WindowInspector.getGlobalWindowViews().singleOrNull { it.hasWindowFocus() } ?: return@FutureTask false
                if ((root !== activity.window.decorView) != dialog) return@FutureTask false
                action(activity, mutableListOf<View>().also { root.visibleTree(it) })
            }
            instrumentation.runOnMainSync(step)
            if (step.get()) return
            SystemClock.sleep(100)
        }
        error("ISO UI step timed out")
    }
}
