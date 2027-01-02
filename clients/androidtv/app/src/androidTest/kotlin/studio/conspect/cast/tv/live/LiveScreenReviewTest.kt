package studio.conspect.cast.tv.live

import android.Manifest.permission.CAMERA
import android.Manifest.permission.RECORD_AUDIO
import android.content.Intent
import android.content.pm.PackageManager.PERMISSION_DENIED
import android.graphics.Bitmap
import android.os.Build
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.view.View
import android.view.ViewGroup
import android.widget.TextView
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import studio.conspect.cast.tv.live.ui.LiveActivity
import studio.conspect.cast.tv.live.ui.LiveLayoutFixture
import studio.conspect.cast.tv.live.ui.LiveLayoutOverrides
import studio.conspect.cast.tv.live.ui.LiveScreenModel
import studio.conspect.cast.tv.live.ui.Slot

@RunWith(AndroidJUnit4::class)
class LiveScreenReviewTest {
    @Test fun capture() {
        val args = InstrumentationRegistry.getArguments()
        assumeTrue(args.containsKey("liveRun"))
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        val app = instrumentation.targetContext
        check(Build.VERSION.SDK_INT == 36 && Build.HARDWARE == "ranchu" && Build.SUPPORTED_ABIS.first() == "x86_64")
        check(ParcelFileDescriptor.AutoCloseInputStream(instrumentation.uiAutomation.executeShellCommand("getprop ro.boot.qemu"))
            .bufferedReader().use { it.readText().trim() } == "1")
        check(app.checkSelfPermission(CAMERA) == PERMISSION_DENIED)
        check(app.checkSelfPermission(RECORD_AUDIO) == PERMISSION_DENIED)
        val scale = requireNotNull(args.getString("isoScale")).toFloat()
        val form = if (app.resources.configuration.smallestScreenWidthDp >= 600) "tablet" else "phone"
        check(form == args.getString("liveForm"))
        val shots = LiveReviewShots(instrumentation, args)
        for ((name, facts) in liveReviewFacts(scale)) {
            verifyLiveReviewState(name, facts)
            val identity = LiveReviewStudioIdentity
            val expectedStudio = if (name == "studio-identity") identity.activeName else identity.incomingName
            val model = LiveScreenModel.screen(facts)
            val visibleActions = model.buttons.filter { it.slot == Slot.GO_LIVE || it.label == "Mic stopped" || it.label == "ISO off" }.map { it.label }
            val expected = listOfNotNull(expectedStudio, model.chip.text, model.chip.pill, model.tally?.text, model.banner, model.noPicture,
                "ISO only".takeIf { model.info?.isoOnly == true }).toSet()
            val controls = model.buttons.filter { it.hold || it.slot == Slot.GO_LIVE }.map { it.label }.toSet()
            val launch = Intent(app, LiveActivity::class.java)
                .putExtra(LiveActivity.EXTRA_ENGINE, identity.incomingEngine)
                .putExtra(LiveActivity.EXTRA_OBJECT, identity.incomingSource)
                .putExtra(LiveActivity.EXTRA_DESTINATION, identity.incomingName)
            instrumentation.runOnMainSync {
                check(LiveLayoutOverrides.current == null)
                LiveLayoutOverrides.current = LiveLayoutFixture(facts, identity.active.takeIf { name == "studio-identity" })
            }
            try {
                ActivityScenario.launch<LiveActivity>(launch).use { scenario ->
                    fun checkVisible() = scenario.onActivity { activity ->
                        check(activity.hasWindowFocus()) { "$name lost window focus" }
                        check(activity.resources.configuration.fontScale == scale)
                        val views = visibleViews(activity.window.decorView).toList()
                        val labels = views.filterIsInstance<TextView>()
                        val visible = labels.filter { fullyVisible(it) && fullyReadable(it) }.map { it.text.toString() }.toSet()
                        val actions = views.filter { fullyVisible(it) }.mapNotNull { it.contentDescription?.toString() }.toSet()
                        check(actions.containsAll(controls)) { "$name missing controls: ${controls - actions}" }
                        model.buttons.singleOrNull { it.slot == Slot.RECORD_ISO && it.label == "ISO off" }?.let { iso ->
                            check("${iso.spokenLabel}, unavailable" in actions) { "$name missing ISO accessibility reason" }
                        }
                        val missing = (expected + visibleActions) - visible
                        check(missing.isEmpty()) { "$name missing visible text: $missing" }
                        if (scale == 2f && "ISO off" in visibleActions) {
                            val iso = labels.single { it.text.toString() == "ISO off" }
                            check(iso.textSize >= 16f * activity.resources.displayMetrics.density) { "$name ISO label did not enlarge" }
                        }
                        if (scale == 2f && name == "interrupted-preview") {
                            val info = checkNotNull(model.info)
                            val mic = labels.single { it.text.toString() == info.micLabel }
                            val hint = labels.single { it.text.toString() == info.right }
                            val meter = views.filterIsInstance<studio.conspect.cast.tv.live.ui.MeterView>().single()
                            fun bounds(v: View) = android.graphics.Rect().apply {
                                check(v.getGlobalVisibleRect(this)) { "$name missing mic status or connection hint" }
                            }
                            check(bounds(mic).bottom <= bounds(meter).top && bounds(meter).bottom <= bounds(hint).top) {
                                "$name connection hint separates the mic from its meter"
                            }
                        }
                        val overlays = listOfNotNull(expectedStudio, model.tally?.text, model.chip.text,
                            model.chip.pill, model.rec, model.noPicture, model.banner).map { text ->
                            val view = labels.single { it.text.toString() == text }
                            text to android.graphics.Rect().apply {
                                check(view.getGlobalVisibleRect(this)) { "$name hidden overlay: $text" }
                            }
                        }
                        overlays.forEachIndexed { i, (label, bounds) ->
                            overlays.drop(i + 1).forEach { (other, otherBounds) ->
                                check(!android.graphics.Rect.intersects(bounds, otherBounds)) { "$name overlaps: $label / $other" }
                            }
                        }
                        if (facts.isoWanted && model.noPicture == null) {
                            val storage = labels.single { it.text.startsWith("ISO · ") }
                            check(fullyVisible(storage) && fullyReadable(storage)) { "$name clipped ISO storage" }
                            model.banner?.let { note ->
                                val warning = labels.single { it.text.toString() == note }
                                val storageBounds = android.graphics.Rect()
                                val warningBounds = android.graphics.Rect()
                                check(storage.getGlobalVisibleRect(storageBounds) && warning.getGlobalVisibleRect(warningBounds))
                                check(!android.graphics.Rect.intersects(storageBounds, warningBounds)) { "$name warning covers ISO storage" }
                            }
                        }
                        if (name == "studio-identity") check(labels.none { it.text.toString() == identity.incomingName })
                    }
                    instrumentation.waitForIdleSync()
                    instrumentation.uiAutomation.waitForIdle(300, 5_000)
                    val focusDeadline = SystemClock.elapsedRealtime() + 12_000
                    var focused = false
                    do {
                        scenario.onActivity { focused = it.hasWindowFocus() }
                        if (focused) break
                        SystemClock.sleep(100)
                    } while (SystemClock.elapsedRealtime() < focusDeadline)
                    checkVisible()
                    // View layout can become idle before the emulator presents the first frame.
                    SystemClock.sleep(850)
                    captureStable(name, instrumentation.uiAutomation, { checkVisible() }) { frame ->
                        shots.record(name, frame)
                    }
                }
            } finally {
                instrumentation.runOnMainSync { LiveLayoutOverrides.current = null }
            }
        }
    }

    private fun captureStable(name: String, automation: android.app.UiAutomation, verify: () -> Unit, save: (Bitmap) -> Unit) {
        var previous: Bitmap? = null
        try {
            repeat(12) {
                verify()
                val raw = checkNotNull(automation.takeScreenshot())
                val current = try { checkNotNull(raw.copy(Bitmap.Config.ARGB_8888, false)) }
                finally { raw.recycle() }
                val before = previous
                previous = current
                val stable = try { before?.sameAs(current) == true } finally { before?.recycle() }
                if (stable) {
                    verify()
                    save(current)
                    return
                }
                SystemClock.sleep(150)
            }
            error("$name did not reach a stable screenshot")
        } finally {
            previous?.recycle()
        }
    }

    private fun fullyReadable(view: TextView): Boolean {
        val layout = view.layout ?: return false
        val width = view.width - view.compoundPaddingLeft - view.compoundPaddingRight
        val height = view.height - view.compoundPaddingTop - view.compoundPaddingBottom
        return layout.lineCount > 0 && layout.height <= height &&
            layout.getLineEnd(layout.lineCount - 1) == view.text.length &&
            (0 until layout.lineCount).all { layout.getEllipsisCount(it) == 0 && layout.getLineMax(it) <= width + 1 }
    }

    private fun fullyVisible(view: View): Boolean {
        val bounds = android.graphics.Rect()
        return view.getGlobalVisibleRect(bounds) && bounds.width() == view.width && bounds.height() == view.height
    }

    private fun visibleViews(view: View): Sequence<View> = sequence {
        if (!view.isShown || !view.getGlobalVisibleRect(android.graphics.Rect())) return@sequence
        yield(view)
        if (view is ViewGroup) for (i in 0 until view.childCount) yieldAll(visibleViews(view.getChildAt(i)))
    }
}
