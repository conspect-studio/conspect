package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.adapt.LinkSample
import studio.conspect.cast.tv.live.adapt.LiveQualityController
import studio.conspect.cast.tv.live.adapt.QualityPolicy
import studio.conspect.cast.tv.live.adapt.Rung
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.session.LiveSupervisor
import studio.conspect.cast.tv.live.session.VideoStep

/** Owner rule (#1156): nothing may reduce the frame rate; a rate below the output rate is a total failure. */
class FrameRateRuleTest {
    private val configs = listOf(LiveVideoConfig(1280, 720, 30, 2_500_000), LiveVideoConfig(640, 360, 30, 1_000_000),
        LiveVideoConfig(360, 640, 30, 1_000_000), LiveVideoConfig(1920, 1080, 30, 6_000_000), LiveVideoConfig(1280, 720, 60, 5_000_000))

    /** Every heat status, battery level, charger state and encoder floor: the step's config keeps the rate. */
    @Test fun everyDeviceStateKeepsTheConfiguredRate() {
        val g = DeviceGovernor()
        for (thermal in listOf(null, 0, 1, 2, 3, 4, 5, 6)) for (battery in 0..100) for (charging in listOf(false, true))
            for (encoder in DeviceStep.entries.filter { it <= DeviceStep.LOWEST_RESOLUTION }) {
                val step = g.target(DeviceFacts(thermal, battery, charging, encoder))
                for (cfg in configs) assertEquals("$thermal/$battery/$charging/$encoder -> $step", cfg.fps, LiveRig.deviceConfig(cfg, step).fps)
            }
    }

    @Test fun heatDuringGrowBackAppliesTheLatestBitrateWithoutAnotherHandover() {
        val full = LiveRig.deviceConfig(configs.first(), DeviceStep.FULL)
        // The pending encoder was built at FULL. Heat changed before its first usable keyframe.
        val hot = LiveRig.deviceConfig(full, DeviceStep.LOWER_BITRATE)
        val requests = mutableListOf<Int>()
        LiveRig.finishHandover(full, hot, { requests.add(it) }, { error("same size must not restart") })
        assertEquals(listOf(1_250_000), requests)
        var reapplied = false
        LiveRig.finishHandover(full, LiveRig.deviceConfig(full, DeviceStep.LOWER_RESOLUTION),
            { error("wrong size must not just change bitrate") }, { reapplied = true })
        assertTrue(reapplied)
    }

    @Test fun heatAndBatteryGiveUpBitrateThenSizeDownTo320x180() {
        val cfg = LiveVideoConfig(1280, 720, 30, 2_500_000)
        val g = DeviceGovernor()
        fun at(thermal: Int, battery: Int = 80) = LiveRig.deviceConfig(cfg, g.target(DeviceFacts(thermal, battery, false)))
        assertEquals(cfg.copy(bitrateBps = 1_250_000), at(2))
        assertEquals(640 to 360, at(3).let { it.width to it.height })
        assertEquals(320 to 180, at(4).let { it.width to it.height })   // thermal-critical, as the background leg
        assertEquals(640 to 360, at(0, 12).let { it.width to it.height }) // battery-12, as the background leg
        assertEquals(320 to 180, at(0, 9).let { it.width to it.height })
        for (c in listOf(at(2), at(3), at(4), at(0, 12), at(0, 9))) assertEquals(30, c.fps)
        assertEquals(listOf(180 to 320), listOf(LiveRig.deviceConfig(LiveVideoConfig(360, 640, 30, 1_000_000), DeviceStep.LOWEST_RESOLUTION))
            .map { it.width to it.height })
    }

    /** A slow encoder steps down to the lowest size, then keeps the rate and says it is overloaded; never audio only. */
    @Test fun aSlowEncoderNeverLowersTheRate() {
        val e = EncoderLoad()
        var step = DeviceStep.FULL
        repeat(200) { step = maxOf(step, e.second(20, 30, step)); assertEquals(30, LiveRig.deviceConfig(configs[0], step).fps) }
        assertEquals(DeviceStep.LOWEST_RESOLUTION, step)
        assertTrue(e.overloaded)
        repeat(30) { e.second(0, 30, step) }
        assertEquals(false, e.overloaded)
    }

    /** The supervisor's ladder (an engine ENCODING hold) and the rig's step ladder: smaller, never slower. */
    @Test fun everyLadderRungKeepsTheRate() {
        for (cfg in configs) {
            assertTrue(LiveRig.stepLadder(cfg).all { it.fps == cfg.fps })
            assertEquals(LiveRig.LOWEST_SHORT, LiveRig.stepLadder(cfg).last().let { minOf(it.width, it.height) })
            assertTrue(LiveSupervisor.ladder(VideoStep(cfg.width, cfg.height, cfg.fps)).all { it.fps == cfg.fps })
        }
    }

    /** The network ladder: every rung at the top's rate; the only rate step is >30 → 30 with a known programme rate. */
    @Test fun theNetworkLadderNeverDropsTheRate() {
        for (top in listOf(Rung(1920, 1080, 30), Rung(1280, 720, 30), Rung(3840, 2160, 30), Rung(1920, 1080, 60))) {
            assertTrue(QualityPolicy.ladder(top).all { it.fps == top.fps })
        }
        assertEquals(setOf(60, 30), QualityPolicy.ladder(Rung(1920, 1080, 60), programmeFps = 30).map { it.fps }.toSet())
        assertTrue(QualityPolicy.ladder(Rung(1920, 1080, 60), programmeFps = 50).all { it.fps == 60 })
        assertEquals(listOf("1080p30", "720p30", "540p30", "360p30", "180p30"), QualityPolicy.ladder(Rung(1920, 1080, 30)).map(Rung::toString))
        // Driven through the worst link: every decision keeps the rate.
        val c = LiveQualityController(QualityPolicy(QualityPolicy.ladder(Rung(1280, 720, 30))))
        var sent = 0L; var lost = 0L
        repeat(200) { i ->
            sent += 500; lost += 300
            val d = c.update(LinkSample(if (i % 3 == 0) 50_000 else 200_000, 900_000, sent, lost))
            assertEquals(30, d.rung.fps)
        }
    }
}
