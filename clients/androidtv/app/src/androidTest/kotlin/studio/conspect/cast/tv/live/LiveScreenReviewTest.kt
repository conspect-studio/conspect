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
            val expected = listOfNotNull(expectedStudio, model.chip.text, model.banner, model.noPicture,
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
                        check(activity.resources.configuration.fontScale == scale)
                        val views = visibleViews(activity.window.decorView).toList()
                        val visible = views.filterIsInstance<TextView>().map { it.text.toString() }.toSet()
                        val actions = views.mapNotNull { it.contentDescription?.toString() }.toSet()
                        check(actions.containsAll(controls)) { "$name missing controls: ${controls - actions}" }
                        check(visible.containsAll(expected)) { "$name missing visible text: ${expected - visible}" }
                        if (name == "studio-identity") check(identity.incomingName !in visible)
                    }
                    instrumentation.waitForIdleSync()
                    instrumentation.uiAutomation.waitForIdle(300, 5_000)
                    checkVisible()
                    // View layout can become idle before the emulator presents the first frame.
                    SystemClock.sleep(850)
                    val raw = checkNotNull(instrumentation.uiAutomation.takeScreenshot())
                    val bitmap = try {
                        checkNotNull(raw.copy(Bitmap.Config.ARGB_8888, false))
                    } finally {
                        raw.recycle()
                    }
                    try {
                        checkVisible()
                        shots.record(name, bitmap)
                    } finally {
                        bitmap.recycle()
                    }
                }
            } finally {
                instrumentation.runOnMainSync { LiveLayoutOverrides.current = null }
            }
        }
    }

    private fun visibleViews(view: View): Sequence<View> = sequence {
        if (!view.isShown || !view.getGlobalVisibleRect(android.graphics.Rect())) return@sequence
        yield(view)
        if (view is ViewGroup) for (i in 0 until view.childCount) yieldAll(visibleViews(view.getChildAt(i)))
    }
}
