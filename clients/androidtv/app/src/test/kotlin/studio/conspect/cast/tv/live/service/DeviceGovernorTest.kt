package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

class DeviceGovernorTest {
    private fun facts(thermal: Int = 0, battery: Int = 80) = DeviceFacts(thermal, battery, charging = false)

    /** The CI background script (run 51786510274): thermal-critical 190–220, battery 12 % 250–270. */
    @Test fun ciSequenceRecoversAMinuteAfterTheLastCauseClears() {
        val g = DeviceGovernor(60_000)
        val seen = sortedMapOf<Int, DeviceStep>()
        for (t in 0..420) {
            val f = when (t) { in 190 until 220 -> facts(thermal = 4); in 250 until 270 -> facts(battery = 12); else -> facts() }
            seen[t] = g.update(f, t * 1_000L)
        }
        assertEquals(DeviceStep.FULL, seen[189])
        assertEquals(DeviceStep.LOWEST_RESOLUTION, seen[190])
        assertEquals(DeviceStep.LOWEST_RESOLUTION, seen[279])
        // Heat cleared at 220: 60 s later only the battery level (cleared at 270) still holds.
        assertEquals(DeviceStep.LOWER_RESOLUTION, seen[280])
        assertEquals(DeviceStep.LOWER_RESOLUTION, seen[329])
        assertEquals(DeviceStep.FULL, seen[330])
        assertEquals(DeviceStep.FULL, seen[420])
    }

    @Test fun downAtOnceAndFlappingDoesNotClimb() {
        val g = DeviceGovernor(60_000)
        assertEquals(DeviceStep.LOWER_RESOLUTION, g.update(facts(thermal = 3), 0))
        assertEquals(DeviceStep.LOWER_RESOLUTION, g.update(facts(), 30_000))
        assertEquals(DeviceStep.LOWER_RESOLUTION, g.update(facts(thermal = 3), 50_000)) // back before the hold ran out
        assertEquals(DeviceStep.LOWER_RESOLUTION, g.update(facts(), 60_000))
        assertEquals(DeviceStep.LOWER_RESOLUTION, g.update(facts(), 119_000))
        assertEquals(DeviceStep.FULL, g.update(facts(), 120_000))
        assertEquals(DeviceStep.AUDIO_ONLY, g.update(facts(thermal = 5), 121_000))
    }
}
