package studio.conspect.cast.tv.live.service

import android.app.Application
import android.content.Intent
import android.os.BatteryManager
import android.os.Handler
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric.buildService
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import studio.conspect.cast.tv.live.media.FrameSink
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.media.PublishClock

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
@LooperMode(LooperMode.Mode.PAUSED)
class LiveServiceMonitorTest {
    @Suppress("DEPRECATION") // Model the sticky BatteryService broadcast the service reads.
    @Test fun sameLowBatteryStepReachesBothRigsAcrossAStop() {
        val lifecycle = buildService(LiveService::class.java).create()
        val service = lifecycle.get()
        service.applicationContext.sendStickyBroadcast(Intent(Intent.ACTION_BATTERY_CHANGED)
            .putExtra(BatteryManager.EXTRA_LEVEL, 12)
            .putExtra(BatteryManager.EXTRA_SCALE, 100)
            .putExtra(BatteryManager.EXTRA_PLUGGED, 0))
        val tick = LiveService::class.java.getDeclaredField("monitorTick").apply { isAccessible = true }
            .get(service) as Runnable
        try {
            repeat(2) { index ->
                val startedAt = index + 1L
                val intent = LiveIntent("eng", "src", camera = true, mic = false, iso = false,
                    returnOn = false, startedAtMs = startedAt)
                service.state().on(LiveEvent.UserStart(intent, startedAt))
                // Attach a real rig without starting capture or a publisher. The service still drives
                // its actual monitor and full-stop effects, and the rig consumes the real step command.
                val rig = LiveRig(InertCamera(), null, LiveVideoConfig(640, 360, 30, 500_000),
                    publisherFor = { _, _, _, _, _, _ -> error("capture not started") }, onChanged = {})
                val handler = LiveRig::class.java.getDeclaredField("h").apply { isAccessible = true }.get(rig) as Handler
                val queue = shadowOf(handler.looper)
                queue.pause()
                service.rig = rig
                try {
                    assertEquals(DeviceStep.FULL, rig.step)
                    tick.run()
                    queue.idle()
                    assertEquals(DeviceStep.LOWER_RESOLUTION, rig.step)
                } finally {
                    service.stopAll()
                    queue.idle()
                }
                assertNull(service.rig)
            }
        } finally {
            lifecycle.destroy()
        }
    }

    /** A rig needs at least one source (as every [LiveIntent] does); this one is never started. */
    private class InertCamera : VideoSource {
        override val domain = PublishClock.Domain.MONOTONIC
        override fun start(encoder: FrameSink, cfg: LiveVideoConfig, failed: (Exception) -> Unit) = error("capture not started")
        override fun stop() = Unit
    }
}
