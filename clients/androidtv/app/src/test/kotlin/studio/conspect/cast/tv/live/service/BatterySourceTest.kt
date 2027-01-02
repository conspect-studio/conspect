package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * Lead (run 51965818828): the governor read the battery from the health HAL property, which 'dumpsys battery set
 * level' never changes, so the emulator's battery legs proved nothing. Level and power now both come from the one
 * sticky ACTION_BATTERY_CHANGED, so they cannot contradict each other.
 */
class BatterySourceTest {
    @Test fun levelAndPowerFromTheBroadcast() {
        assertEquals(12 to false, BatteryLevel.of(12, 100, 0))
        assertEquals(50 to false, BatteryLevel.of(1, 2, 0))
        assertEquals(5 to true, BatteryLevel.of(5, 100, 1))   // AC
        assertEquals(5 to true, BatteryLevel.of(5, 100, 2))   // USB
        assertEquals(5 to true, BatteryLevel.of(5, 100, 4))   // wireless
    }

    @Test fun missingExtrasOrScaleZeroReadAsFullAndUnplugged() {
        assertEquals(100 to false, BatteryLevel.of(-1, 100, 0))
        assertEquals(100 to false, BatteryLevel.of(40, 0, 0))
        assertEquals(100 to false, BatteryLevel.of(40, -1, 0))
        assertEquals(100 to false, BatteryLevel.of(250, 100, 0))
        assertEquals(listOf(true, true, true, false, false), listOf(BatteryLevel.unknown(-1, 100), BatteryLevel.unknown(40, 0),
            BatteryLevel.unknown(101, 100), BatteryLevel.unknown(0, 100), BatteryLevel.unknown(100, 100)))
    }

    @Test fun theLogLineSaysLevelStepAndWarning() {
        val w = BatteryWarning(); val g = DeviceGovernor()
        for ((pct, step, warn) in listOf(Triple(16, "FULL", "-"), Triple(15, "LOWER_RESOLUTION", "15"),
                Triple(10, "LOWEST_RESOLUTION", "10"), Triple(5, "LOWEST_RESOLUTION", "5"))) {
            val f = DeviceFacts(null, pct, charging = false)
            w.update(pct, false)
            assertEquals("device battery=$pct plugged=false thermal=-1 step=$step warning=$warn",
                DeviceLine.of(f, g.update(f, 0), w.showing))
        }
        w.update(5, true)
        assertEquals("device battery=5 plugged=true thermal=-1 step=LOWEST_RESOLUTION warning=-",
            DeviceLine.of(DeviceFacts(null, 5, charging = true), g.update(DeviceFacts(null, 5, charging = true), 1), w.showing))
    }
}
