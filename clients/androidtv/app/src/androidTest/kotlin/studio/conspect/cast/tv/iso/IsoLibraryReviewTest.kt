package studio.conspect.cast.tv.iso

import android.Manifest.permission.CAMERA
import android.Manifest.permission.RECORD_AUDIO
import android.content.pm.PackageManager.PERMISSION_DENIED
import android.graphics.Bitmap
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.view.View
import android.view.ViewGroup
import android.view.inspector.WindowInspector
import android.widget.Button
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import androidx.media3.common.util.UnstableApi
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import studio.conspect.cast.tv.R.string as S
import studio.conspect.cast.tv.iso.library.IsoLibraryActivity
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.iso.store.IsoClipStore.Status
import studio.conspect.cast.tv.iso.ui.ActiveCapture
import studio.conspect.cast.tv.iso.ui.ActiveCaptureView
import studio.conspect.cast.tv.iso.ui.CaptureChoice
import studio.conspect.cast.tv.iso.ui.CaptureChoiceView
import studio.conspect.cast.tv.iso.ui.IsoViews
import studio.conspect.cast.tv.link.ShellActivity
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.FutureTask

/** Actual library windows and isolated choice controls with test data. Never start capture or export. */
@RunWith(AndroidJUnit4::class)
@androidx.annotation.OptIn(UnstableApi::class)
class IsoLibraryReviewTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val app = instrumentation.targetContext
    private lateinit var shots: File
    private data class Case(val name: String, val status: Status?, val label: Int, val reason: Int? = null)
    private val cases = listOf(
        Case("normal", Status.COMPLETE, S.iso_library_saved),
        Case("partial", Status.INTERRUPTED, S.iso_library_interrupted, S.iso_library_interrupted_reason),
        Case("low-space", Status.LOW_SPACE, S.iso_library_low, S.iso_library_low_reason),
        Case("recovered", Status.RECOVERED, S.iso_library_recovered, S.iso_library_recovered_reason),
        Case("unknown", Status.UNKNOWN, S.iso_library_unknown, S.iso_library_unknown_reason),
        Case("unplayable", null, S.iso_library_incomplete, S.iso_library_reason),
        Case("no-export", null, S.iso_library_incomplete, S.iso_library_no_export),
    )
    private fun Case.id() = "8600000${cases.indexOf(this) + 1}-0000-4000-8000-000000000000"
    private fun Case.title() = app.getString(S.iso_library_take, id().take(8))

    @Test fun review() {
        val args = InstrumentationRegistry.getArguments()
        assumeTrue(args.getString("isoReview") == "private-blue-fixtures")
        if (Build.VERSION.SDK_INT != 36) error("requires API 36")
        check(Build.HARDWARE == "ranchu" && Build.SUPPORTED_ABIS.first() == "x86_64")
        check(ParcelFileDescriptor.AutoCloseInputStream(instrumentation.uiAutomation.executeShellCommand("getprop ro.boot.qemu"))
            .bufferedReader().use { it.readText().trim() } == "1")
        val tablet = app.resources.configuration.smallestScreenWidthDp >= 600
        check(args.getString("isoForm") == if (tablet) "tablet" else "phone")
        check(app.checkSelfPermission(CAMERA) == PERMISSION_DENIED && app.checkSelfPermission(RECORD_AUDIO) == PERMISSION_DENIED)
        val scale = args.getString("isoScale") ?: "1.0"
        check(scale == "1.0" || scale == "2.0")
        val large = scale == "2.0"
        shots = File(app.cacheDir, if (large) "iso-review-large" else "iso-review")
        check(shots.mkdir())
        val store = seed()
        val initial = store.list()
        try {
            for (case in cases.filter { !large || it.status == null }) ActivityScenario.launch(IsoLibraryActivity::class.java).use { scenario ->
                lateinit var root: View
                scenario.onActivity {
                    check(it.resources.configuration.fontScale == scale.toFloat())
                    root = it.window.decorView
                }
                await(root) { views -> cases.all { item ->
                    val row = views.singleOrNull { it.tag == item.id() }
                    row != null && row.tree().has(item.title()) && row.tree().has(app.getString(item.label))
                } }
                if (case == cases.first()) capture("list", root) { views ->
                    views.visible(app.getString(S.iso_library_title)) && cases.take(2).all { item ->
                        views.visible(item.title()) && views.visible(app.getString(item.label))
                    }
                }
                await(root) { views -> views.single { it.tag == case.id() }.click() }
                val label = app.getString(case.label)
                val reason = case.reason?.let { app.getString(it) }
                val export = app.getString(S.iso_library_export)
                val rawExport = app.getString(S.iso_library_export_raw)
                await(root) { views ->
                    if (!views.has(app.getString(S.iso_library_delete))) return@await false
                    val title = views.filterIsInstance<TextView>().single { it.text.toString() == case.title() }
                    generateSequence(title.parent) { it.parent }.filterIsInstance<ScrollView>().first().scrollTo(0, 0)
                    true
                }
                capture(case.name, root) { views ->
                    val playable = case.status != null
                    views.visible(case.title()) && views.visible(label) && (reason == null || views.visible(reason)) &&
                        views.has(export) == playable && views.has(app.getString(S.iso_library_silent)) == playable &&
                        (if (playable || case.reason == S.iso_library_no_export) !views.has(rawExport) else views.filterIsInstance<Button>()
                            .singleOrNull { it.text.toString() == rawExport }?.let { it.fullyVisible() && it.isEnabled && it.isClickable } == true) &&
                        views.filterIsInstance<Button>().any { it.text.startsWith(app.getString(S.iso_library_play)) } == playable &&
                        (playable || views.has(app.getString(S.iso_library_keep)))
                }
                if (case.name == "no-export") {
                    val delete = app.getString(S.iso_library_delete)
                    val cancel = app.getString(S.iso_library_cancel)
                    await(root) { it.button(delete).click() }
                    capture("repair-delete-confirm", root, dialog = true) { views ->
                        views.visible(app.getString(S.iso_library_confirm, case.title())) &&
                            views.visible(app.getString(S.iso_library_explain)) &&
                            views.visible(app.getString(S.iso_library_permanent)) &&
                            views.visible(cancel) && views.button(cancel).hasFocus()
                    }
                    await(root, dialog = true) { it.button(cancel).click() }
                    capture("repair-delete-cancel", root) { views ->
                        views.visible(delete) && views.button(delete).hasFocus() && views.has(case.title())
                    }
                }
                if (case.status == Status.INTERRUPTED) {
                    await(root) { views -> views.button(export).click() }
                    capture("export-warning", root, dialog = true) { views ->
                        listOf(case.title(), label, checkNotNull(reason), app.getString(S.iso_library_confirm_export),
                            app.getString(S.iso_library_available), app.getString(S.iso_library_choose),
                            app.getString(S.iso_library_cancel)).all { views.visible(it) }
                    }
                    await(root, dialog = true) { it.button(app.getString(S.iso_library_cancel)).click() }
                    capture("cancel", root) { views ->
                        views.button(export).hasFocus() && views.visible(export) && views.has(case.title()) &&
                            views.has(label) && !views.has(app.getString(S.iso_library_choose))
                    }
                }
            }
            check(initial == store.list() && store.incompleteIds().sorted() == cases.filter { it.status == null }.map { it.id() })
        } finally {
            cases.forEach { check(store.delete(it.id())) }
        }
        if (!large) {
            reviewChoices(both = true)
            reviewChoices(both = false)
            reviewActive(fileOnly = false)
            reviewActive(fileOnly = true)
            checkRetiredSetup()
        }
        check(store.list().isEmpty() && store.incompleteIds().isEmpty())
        check(app.checkSelfPermission(CAMERA) == PERMISSION_DENIED && app.checkSelfPermission(RECORD_AUDIO) == PERMISSION_DENIED)
    }

    /** Replay queued input on replaced controls without opening hardware or requesting access. */
    private fun checkRetiredSetup() {
        ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
            lateinit var decor: View
            scenario.onActivity { decor = it.window.decorView }
            await(decor) { decor.isShown && decor.isLaidOut }
            scenario.onActivity { host ->
                val events = mutableListOf<String>()
                val setup = IsoViews(host)
                setup.cameras(listOf("Rear", "Front"), 0) { events.add("camera:$it") }
                setup.mic(false) { events.add("mic:$it") }
                val old = setup.primary("Preview") { events.add("old") }
                setup.showSetupColumn()
                val controls = host.window.decorView.tree()
                val mic = controls.filterIsInstance<Switch>().single()
                val front = controls.button("Front")
                val current = setup.primary("Updated") { events.add("current") }
                check(!old.isAttachedToWindow)
                old.performClick()
                mic.performClick()
                front.performClick()
                current.performClick()
                val expected = listOf("mic:true", "camera:1", "current")
                check(events == expected)
                host.setContentView(View(host))
                for (control in listOf(mic, front, current)) {
                    check(!control.isAttachedToWindow)
                    control.performClick()
                }
                check(events == expected)
            }
        }
    }

    /** Frozen local telemetry, never an IsoController instance or a sensor submission. */
    private fun reviewActive(fileOnly: Boolean) {
        val destination = "Test only · Local sink"
        val save = "Stop recording and save"
        val events = mutableListOf<String>()
        ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
            lateinit var root: View
            lateinit var panel: ActiveCaptureView
            scenario.onActivity { host ->
                root = host.window.decorView
                var state = IsoState(busy = true, active = true, recording = true, microphone = true, startedAtMillis = 1000)
                val stops = TakeStops({
                    events.add("save")
                    state = state.copy(recording = false)
                    true
                }, { events.add("last") }, { error("Stop all was not requested") })
                val controls = BothControls(stops, { events.add("video") }, { events.add("mic") }, true)
                val model = ActiveCapture(CaptureChoice.Selection(true, true, true, true), destination, controls)
                panel = ActiveCaptureView(host, model, true, "Rear camera") {
                    ActiveCaptureView.Reading(state, 373_000, IsoController.StorageReading(5_900_000_000, 2_500_000_000), 725, 312)
                }
                panel.render()
            }
            fun shot(name: String, tracks: String, primary: String, saving: Boolean = false) {
                await(root) { it.filterIsInstance<ScrollView>().single().scrollTo(0, 0); true }
                capture(name, root) { views ->
                    views.visible(destination) && views.visible(tracks) && views.visible(primary) &&
                        views.button(primary).isEnabled && views.visible(if (saving) "Saving private file…" else "Recording") &&
                        views.has("00:06:12") == !saving && views.has(save) == !saving &&
                        views.has("Recording mic · Relative peak 725") == !saving &&
                        views.has("Local mic level · Relative peak 312") == !fileOnly &&
                        views.has("Stop live mic") == !fileOnly && views.has("Stop sharing") == !fileOnly &&
                        views.has("Stop live video") == (name == "active-both")
                }
            }
            try {
                if (fileOnly) {
                    scenario.clickVisible("Stop sharing")
                    shot("active-file-only", "Sharing stopped", save)
                    scenario.onActivity { check(events == listOf("video", "mic", "last")) }
                } else {
                    shot("active-both", "Local only · Camera + mic", "Stop all")
                    scenario.clickVisible("Stop live video")
                    shot("active-mic-only", "Local only · Mic only", "Stop all")
                    scenario.clickVisible(save)
                    shot("active-saving", "Local only · Mic only", "Stop all", saving = true)
                    scenario.onActivity { check(events == listOf("video", "save")) }
                }
            } finally { scenario.onActivity { panel.close() } }
        }
    }

    private fun reviewChoices(both: Boolean) {
        val destination = "Test only · Studio A / A7C4"
        ActivityScenario.launch(ShellActivity::class.java).use { scenario ->
            lateinit var root: View
            scenario.onActivity { host ->
                root = host.window.decorView
                CaptureChoiceView(host, both, if (both) "rear camera" else "", destination, "Test · 5.9 GB free") {
                    error("Review must never submit")
                }.show()
            }
            fun toggle(label: String) = await(root) { views ->
                views.filterIsInstance<Switch>().single { it.text.toString() == label }.click()
            }
            fun shot(name: String, summary: String, vararg enabled: String) {
                val action = if (both) "Start sharing and recording" else "Share microphone"
                await(root) { views -> views.filterIsInstance<ScrollView>().single().scrollTo(0, 0); true }
                capture(name, root) { views ->
                    val switches = views.filterIsInstance<Switch>()
                    views.visible(destination) && views.has(summary) && views.visible(action) &&
                        views.button(action).isEnabled == enabled.isNotEmpty() &&
                        switches.size == (if (both) 4 else 1) && switches.all { it.isEnabled && it.fullyVisible() } &&
                        switches.filter { it.isChecked }.map { it.text.toString() } == enabled.toList()
                }
            }
            if (both) {
                shot("choice-off", "Choose both camera switches to start.")
                toggle("Share rear camera · Off")
                toggle("Share microphone · Off")
                toggle("Save rear camera here · Off")
                shot("choice-live-mic", "Will share video + mic. File: silent.",
                    "Share rear camera · On", "Share microphone · On", "Save rear camera here · On")
                toggle("Share microphone · On")
                toggle("Record microphone · Off")
                shot("choice-record-mic", "Will share video only. File: video + mic.",
                    "Share rear camera · On", "Save rear camera here · On", "Record microphone · On")
            } else {
                toggle("Share microphone · Off")
                shot("choice-mic-only", "Will share microphone only. No local recording.", "Share microphone · On")
            }
        }
    }

    private fun seed(): IsoClipStore {
        val bytes = instrumentation.context.assets.open("iso/silent.mp4").use { it.readBytes() }
        val sha = MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }
        check(sha == "66da9f3cc77b779a0f17e1f1eefaf737c73dcd36e760ad27ae2178468673daca")
        val store = IsoClipStore(app.noBackupFilesDir) { file, audio -> !audio && IsoClipProbe.inspect(file, false) != null }
        val root = File(app.noBackupFilesDir, "iso-clips")
        check(checkNotNull(root.list()).isEmpty())
        cases.forEachIndexed { index, case ->
            val dir = File(root, case.id())
            check(dir.mkdir())
            val file = File(dir, "pending-silent.mp4")
            file.writeBytes(when {
                case.reason == S.iso_library_no_export -> byteArrayOf()
                case.status == null -> bytes.copyOf(32)
                else -> bytes
            })
            check(file.setLastModified(1_735_732_800_000L - index * 60_000L))
            if (case.status != null && case.status != Status.RECOVERED) {
                check(store.publish(case.id(), case.status)?.status == case.status)
            }
        }
        check(store.recover().single().status == Status.RECOVERED)
        check(store.list().map { it.status } == cases.mapNotNull { it.status })
        check(store.incompleteIds().sorted() == cases.filter { it.status == null }.map { it.id() })
        check(store.needsRepairBytes(cases.single { it.name == "unplayable" }.id()) == 32L)
        check(store.needsRepairBytes(cases.single { it.name == "no-export" }.id()) == 0L)
        return store
    }

    private fun View.tree(): List<View> = buildList {
        if (!isShown) return@buildList
        add(this@tree)
        if (this@tree is ViewGroup) for (i in 0 until childCount) addAll(getChildAt(i).tree())
    }
    private fun List<View>.has(label: String) = any { it is TextView && it.text.toString() == label }
    private fun List<View>.button(label: String) = filterIsInstance<Button>().single { it.text.toString() == label }
    private fun List<View>.visible(label: String) = any {
        it is TextView && it.text.toString() == label && it.fullyVisible()
    }
    private fun View.fullyVisible(): Boolean {
        val box = Rect()
        return isLaidOut && getGlobalVisibleRect(box) && box.height() == height && box.width() == width
    }
    private fun View.click(): Boolean {
        if (!isLaidOut || !isEnabled) return false
        if (requestRectangleOnScreen(Rect(0, 0, width, height), true)) return false
        if (!fullyVisible()) return false
        if (this !is Switch) return performClick()
        clickChoiceOnce()
        return true
    }

    private fun await(root: View, dialog: Boolean = false, action: (List<View>) -> Boolean) {
        val deadline = SystemClock.elapsedRealtime() + 12_000
        while (SystemClock.elapsedRealtime() < deadline) {
            val checkWindow = FutureTask {
                val focused = WindowInspector.getGlobalWindowViews().singleOrNull { it.hasWindowFocus() }
                focused != null && (focused !== root) == dialog && action(focused.tree())
            }
            instrumentation.runOnMainSync(checkWindow)
            if (checkWindow.get()) return
            SystemClock.sleep(100)
        }
        error("Library state not visible")
    }

    private fun capture(name: String, root: View, dialog: Boolean = false, expected: (List<View>) -> Boolean) {
        instrumentation.sendStatus(2, Bundle().apply { putString("iso_review", name) })
        instrumentation.waitForIdleSync()
        await(root, dialog, expected)
        instrumentation.uiAutomation.waitForIdle(300, 5000)
        // Accessibility idle can predate the first composited detail frame on SwiftShader.
        SystemClock.sleep(850)
        await(root, dialog, expected)
        // The view hierarchy can advance before SurfaceFlinger presents the new window.
        // Require visible status ink within the first rows, not merely a loaded view tree.
        val bounds = mutableListOf<Rect>()
        if (name == "list") await(root) { views ->
            bounds.clear()
            cases.take(2).all { item ->
                val label = views.filterIsInstance<TextView>().singleOrNull {
                    it.text.toString() == app.getString(item.label) && it.fullyVisible()
                } ?: return@all false
                val xy = IntArray(2)
                label.getLocationOnScreen(xy)
                bounds.add(Rect(xy[0], xy[1], xy[0] + label.width, xy[1] + label.height))
            }
        }
        val deadline = SystemClock.elapsedRealtime() + 10_000
        fun screen(): android.graphics.Bitmap {
            val raw = checkNotNull(instrumentation.uiAutomation.takeScreenshot())
            if (raw.config != android.graphics.Bitmap.Config.HARDWARE) return raw
            return try { checkNotNull(raw.copy(android.graphics.Bitmap.Config.ARGB_8888, false)) }
            finally { raw.recycle() }
        }
        var bitmap = screen()
        // Do not publish the old list while the selected detail is still being composited.
        // Skip system bars and the scroll indicator when comparing sequential frames.
        fun stable(): Boolean {
            SystemClock.sleep(300)
            val next = screen()
            val previous = bitmap
            bitmap = next
            return try {
                (next.height / 12 until next.height * 11 / 12 step 12).all { y ->
                    (next.width / 20 until next.width * 19 / 20 step 12).all { x ->
                        previous.getPixel(x, y) == next.getPixel(x, y)
                    }
                }
            } finally { previous.recycle() }
        }
        while (!stable() || !bounds.all { box ->
            (box.top until box.bottom step 2).any { y -> (box.left until box.right step 2).any { x ->
                android.graphics.Color.green(bitmap.getPixel(x, y)) > 150
            } }
        }) {
            bitmap.recycle()
            check(SystemClock.elapsedRealtime() < deadline) { "List pixels not presented" }
            SystemClock.sleep(100)
            bitmap = screen()
        }
        try {
            await(root, dialog, expected)
            File(shots, "$name.png").outputStream().use { check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)) }
        } finally {
            bitmap.recycle()
        }
    }
}
