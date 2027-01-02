package studio.conspect.cast.tv.live.ui

import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.live.service.Check
import studio.conspect.cast.tv.live.service.Facts
import studio.conspect.cast.tv.live.service.Readiness

class ReadinessListTest {
    private val f = Facts(wantCamera = true, wantMic = true, wantIso = true, camera = true, mic = true, notifications = true,
        batteryExempt = false, dataSaverBlocks = true, backgroundDataOff = null, manufacturer = "samsung",
        batteryPercent = 41, charging = false, freeBytes = Long.MAX_VALUE)

    @Test fun threeToCheckThenMarkAsDoneMakesTwo() {
        val rows = Readiness.rows(f)
        assertEquals(3, LiveScreenModel.toCheck(rows))
        val (check, ok) = ReadinessList.items(rows)
        assertEquals(listOf(Check.BATTERY_EXEMPTION, Check.BACKGROUND_DATA, Check.MAKER_BATTERY), check.map { it.check })
        assertEquals(listOf(Fix.OPEN_GUIDE, Fix.MARK_DONE), check.last().fixes.map { it.first })
        assertTrue(ok.any { it.check == Check.BATTERY && it.state == "41 %" }) // 41 % and not charging is fine
        val after = Readiness.rows(f.copy(makerDone = true))
        assertEquals(2, LiveScreenModel.toCheck(after))
        assertEquals("Marked as done", ReadinessList.items(after).second.single { it.check == Check.MAKER_BATTERY }.state)
    }

    @Test fun batteryWarnsOnlyBelow20() {
        val low = ReadinessList.items(Readiness.rows(f.copy(batteryPercent = 15))).first
        assertTrue(low.any { it.check == Check.BATTERY })
    }
}
