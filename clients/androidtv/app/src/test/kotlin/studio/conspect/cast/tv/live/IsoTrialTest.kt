package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.media.IsoTrial
import studio.conspect.cast.tv.live.service.SwitchPlan

/** Lead (corrections 2 and 6). */
class IsoTrialTest {
    @Test fun theTrialNeverStartsWarmOnLowBatteryOrDuringATake() {
        assertNull(IsoTrial.mayStart(80, false, 0, live = false, recording = false))
        assertEquals("the phone is warm", IsoTrial.mayStart(80, true, 1, false, false))
        assertEquals("the battery is low", IsoTrial.mayStart(20, false, 0, false, false))
        assertNull(IsoTrial.mayStart(20, true, 0, false, false))
        assertEquals("not while live or recording", IsoTrial.mayStart(80, true, 0, live = true, recording = false))
        assertEquals("the battery is low", IsoTrial.mayStart(null, false, null, false, false))
    }

    @Test fun aResultIsStoredAndReadBackAndJudged() {
        val r = IsoTrial.judge(worstStallMs = 140, repeats = 3, ingestSkips = 0, isoDropped = 0, superseded = 0, reserveBytes = 512L shl 20, outputs = 300)
        assertTrue(r.ok)
        assertEquals(r, IsoTrial.Result.parse(r.text()))
        assertFalse(IsoTrial.judge(140, 0, 0, 2, 0, 0, 300).ok)
        assertFalse(IsoTrial.judge(140, 0, 0, 0, 1, 0, 300).ok)
        assertFalse(IsoTrial.judge(140, 0, 0, 0, 0, 0, 0).ok)
        assertNull(IsoTrial.Result.parse("stall=x"))
        assertEquals("pixel|0|3840x2160@30", IsoTrial.Key("pixel", "0", 3840, 2160, 30).text())
    }

    @Test fun aSwitchOverlapsOnlyWhereThePhoneListsBothCamerasTogether() {
        assertEquals(SwitchPlan.Way.OVERLAP, SwitchPlan.way("0", "1", listOf(setOf("0", "1"))))
        assertEquals(SwitchPlan.Way.CLOSE_THEN_OPEN, SwitchPlan.way("0", "1", listOf(setOf("0", "2"))))
        assertEquals(SwitchPlan.Way.CLOSE_THEN_OPEN, SwitchPlan.way("0", "1", emptyList()))
        assertEquals(12, SwitchPlan.gapFrames(1_000_000_000, 1_400_000_000, 30))
        assertEquals(0, SwitchPlan.gapFrames(1_000_000_000, 900_000_000, 30))
    }
}
