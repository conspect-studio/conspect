package studio.conspect.cast.tv.live.ui

import android.content.Intent
import android.os.Looper
import android.os.SystemClock
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.widget.LinearLayout
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowChoreographer
import studio.conspect.cast.tv.live.service.LiveController
import studio.conspect.cast.tv.live.service.LiveEvent
import studio.conspect.cast.tv.live.service.LiveIntent
import studio.conspect.cast.tv.live.service.LiveMode
import studio.conspect.cast.tv.live.service.LiveService
import studio.conspect.cast.tv.live.service.ReadinessProbe
import java.time.Duration
import java.util.concurrent.TimeUnit

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
@LooperMode(LooperMode.Mode.PAUSED)
class LiveStopHoldTest {
    @Test fun selectedCameraSurvivesActivityRecreation() {
        val savedState = android.os.Bundle().apply { putString("cameraId", "front-camera") }
        val controller = Robolectric.buildActivity(LiveActivity::class.java).create(savedState)
        try {
            val nextState = android.os.Bundle()
            controller.saveInstanceState(nextState)
            org.junit.Assert.assertEquals("front-camera", nextState.getString("cameraId"))
        } finally {
            controller.destroy()
        }
    }

    @Test fun statusAndSiblingChangesPreserveHoldButPauseAndReplacementPreventAStop() = exerciseHold(false)

    @Test @Config(sdk = [35], qualifiers = "land")
    fun landscapeHeightChangeWaitsForReleaseOrCompletion() = exerciseHold(true)

    private fun exerciseHold(changeHeight: Boolean) {
        // By default each animation frame advances Robolectric's clock inline, so HoldButton's frame loop would
        // finish the whole hold inside any idle. Deliver frames only as the test advances time.
        ShadowChoreographer.setPaused(true)
        ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
        val serviceLife = Robolectric.buildService(LiveService::class.java).create()
        val screenIntent = Intent(RuntimeEnvironment.getApplication(), LiveActivity::class.java)
            .putExtra(LiveActivity.EXTRA_INTERRUPTED, true) // Never open the pre-live camera in this test.
        val activityLife = Robolectric.buildActivity(LiveActivity::class.java, screenIntent).setup()
        val activity = activityLife.get()
        val main = shadowOf(Looper.getMainLooper())
        // Layout passes, and messages queued behind them, need frames.
        fun frames() = repeat(5) { main.idleFor(20, TimeUnit.MILLISECONDS) }
        frames()
        ReadinessProbe.takeShownOnce(activity, "first_leave") // Keep pause cleanup independent of the education dialog.
        val service = serviceLife.get()
        val state = service.state()
        val intent = LiveIntent("engine", "source", camera = false, mic = true, iso = false,
            returnOn = false, startedAtMs = 42)
        state.on(LiveEvent.UserStart(intent, 100))
        LiveActivity::class.java.getDeclaredField("service").apply { isAccessible = true }.set(activity, service)
        @Suppress("UNCHECKED_CAST")
        val observer = LiveActivity::class.java.getDeclaredField("listener").apply { isAccessible = true }
            .get(activity) as (LiveController) -> Unit
        try {
            service.observe(observer)
            frames()
            val initialStop = checkNotNull(findStop(activity.findViewById(android.R.id.content)))
            assertTrue(initialStop.isAttachedToWindow)

            // Reproduce the side panel's remaining height after a status line wraps. Dispatch the
            // publish synchronously, before the next Android layout pass can restore the measured bounds.
            fun shrinkPanel() {
                val slots = LiveActivity::class.java.getDeclaredField("slots").apply { isAccessible = true }.get(activity) as View
                val height = (155 * activity.resources.displayMetrics.density).toInt()
                val changed = if (slots.height == height) height * 2 else height
                // Persist the height too: otherwise the next layout pass restores it and there is nothing to reflow.
                slots.layoutParams = (slots.layoutParams as LinearLayout.LayoutParams).also { it.height = changed; it.weight = 0f }
                slots.layout(slots.left, slots.top, slots.right, slots.top + changed)
            }

            if (changeHeight) {
                press(initialStop)
                shrinkPanel()
                observer(state)
                assertSame(initialStop, findStop(activity.findViewById(android.R.id.content)))
                val now = SystemClock.uptimeMillis()
                val cancel = MotionEvent.obtain(now, now, MotionEvent.ACTION_CANCEL, 1f, 1f, 0)
                try { initialStop.dispatchTouchEvent(cancel) } finally { cancel.recycle() }
                frames()
                assertNotSame(initialStop, findStop(activity.findViewById(android.R.id.content)))
                assertTrue((state.mode as? LiveMode.Running)?.live == true)
            }
            val stop = checkNotNull(findStop(activity.findViewById(android.R.id.content)))
            press(stop)
            main.idleFor(500, TimeUnit.MILLISECONDS)
            // The publisher now reports a prior send, so the status changes from Connecting to Not sending.
            service.everSent = true
            observer(state)
            assertSame(stop, findStop(activity.findViewById(android.R.id.content)))
            activityLife.pause()
            activityLife.resume()
            main.idleFor(HoldButton.HOLD_MS, TimeUnit.MILLISECONDS)
            assertTrue((state.mode as? LiveMode.Running)?.live == true)

            assertSame(stop, findStop(activity.findViewById(android.R.id.content)))
            press(stop)
            main.idleFor(500, TimeUnit.MILLISECONDS)
            // Replace the controller's broadcast before its next screen publish. The old control is still visible.
            state.on(LiveEvent.StopAll)
            val replacement = intent.copy(startedAtMs = 43)
            state.on(LiveEvent.UserStart(replacement, 101))
            assertSame(stop, findStop(activity.findViewById(android.R.id.content)))
            main.idleFor(HoldButton.HOLD_MS, TimeUnit.MILLISECONDS)
            assertTrue((state.mode as? LiveMode.Running)?.intent == replacement)

            observer(state)
            val current = checkNotNull(findStop(activity.findViewById(android.R.id.content)))
            assertNotSame(stop, current)
            press(current)
            main.idleFor(500, TimeUnit.MILLISECONDS)
            // The mic changes during the hold. Both the existing stop action and the new mic action must work.
            val root = activity.findViewById<ViewGroup>(android.R.id.content)
            val mic = checkNotNull(findMic(root))
            state.on(LiveEvent.ToggleMute)
            if (changeHeight) shrinkPanel()
            observer(state)
            assertTrue(state.muted)
            val mutedMic = checkNotNull(findMic(root))
            assertNotSame(mic, mutedMic)
            mic.performClick() // A stale callback from the replaced cell cannot toggle the microphone.
            assertTrue(state.muted)
            assertTrue(mutedMic.performClick())
            assertFalse(state.muted)
            assertSame(current, findStop(activity.findViewById(android.R.id.content)))
            assertTrue(current.isAttachedToWindow)
            main.idleFor(HoldButton.HOLD_MS - 500 + 100, TimeUnit.MILLISECONDS)
            assertFalse(state.mode is LiveMode.Running)
            assertNotSame(current, findStop(activity.findViewById(android.R.id.content)))
        } finally {
            service.unobserve(observer)
            activityLife.pause().stop().destroy()
            serviceLife.destroy()
        }
    }

    private fun press(button: HoldButton) {
        val now = SystemClock.uptimeMillis()
        val down = MotionEvent.obtain(now, now, MotionEvent.ACTION_DOWN, 1f, 1f, 0)
        try { assertTrue(button.dispatchTouchEvent(down)) } finally { down.recycle() }
    }

    private fun findMic(view: View): View? = when {
        view.contentDescription?.toString() in setOf("Mic on", "Mic muted") -> view
        view is ViewGroup -> (0 until view.childCount).firstNotNullOfOrNull { findMic(view.getChildAt(it)) }
        else -> null
    }

    private fun findStop(view: View): HoldButton? = when (view) {
        is HoldButton -> view.takeIf { it.glyph == HoldButton.Glyph.STOP_LIVE }
        is ViewGroup -> (0 until view.childCount).firstNotNullOfOrNull { findStop(view.getChildAt(it)) }
        else -> null
    }
}
