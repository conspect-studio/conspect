package studio.conspect.cast.tv.live.service

import org.junit.Assert.*
import org.junit.Test

class OffScreenTrackerTest {
    @Test fun leavingWhileLiveAlertsOnceWithAHaptic() {
        val t = OffScreenTracker()
        assertEquals(listOf(OffScreenEvent.LEFT_WHILE_LIVE), t.visibility(onScreen = false, live = true))
        assertEquals(emptyList<OffScreenEvent>(), t.visibility(onScreen = false, live = true))
        t.visibility(onScreen = true, live = true)
        assertEquals(emptyList<OffScreenEvent>(), OffScreenTracker().visibility(onScreen = false, live = false))
    }

    @Test fun leavingWithOnlyIsoRunningDoesNotClaimWeAreBroadcasting() {
        val t = OffScreenTracker()
        assertTrue(t.visibility(onScreen = false, live = false).isEmpty())
        assertFalse(t.shouldAlertLeft(live = false))
    }

    @Test fun stopDuringLeftAlertDelaySuppressesTheBroadcastClaim() {
        val t = OffScreenTracker()
        assertEquals(listOf(OffScreenEvent.LEFT_WHILE_LIVE), t.visibility(onScreen = false, live = true))
        assertTrue(t.shouldAlertLeft(live = true))
        assertFalse(t.shouldAlertLeft(live = false))
        t.visibility(onScreen = true, live = true)
        assertFalse(t.shouldAlertLeft(live = true))
    }

    @Test fun aBlipNeverAlertsALossAlertsAfterGraceAndRestoreFollowsIt() {
        val t = OffScreenTracker()
        t.visibility(false, true)
        assertTrue(t.tick(0, sending = true, inCall = false, lowered = false).isEmpty())
        assertTrue(t.tick(1_000, false, false, false).isEmpty())
        assertTrue(t.tick(4_000, true, false, false).isEmpty()) // 3 s blip: nothing said, nothing to restore
        assertTrue(t.tick(10_000, false, false, false).isEmpty())
        assertEquals(listOf(OffScreenEvent.NOT_SENDING), t.tick(15_000, false, false, false))
        assertTrue(t.tick(60_000, false, false, false).isEmpty()) // said once
        assertEquals(listOf(OffScreenEvent.RESTORED), t.tick(250_000, true, false, false))
        assertEquals(240_000L, t.takeAwayNoteMs())
        assertNull(t.takeAwayNoteMs())
    }

    @Test fun nothingAlertsBeforeTheFirstSendingNorWhileOnScreen() {
        val t = OffScreenTracker()
        t.visibility(false, true)
        assertTrue(t.tick(0, false, false, false).isEmpty())
        assertTrue(t.tick(30_000, false, false, false).isEmpty()) // still dialling: not a loss
        val v = OffScreenTracker()
        v.tick(0, true, false, false)
        assertTrue(v.tick(1_000, false, true, true).isEmpty())
        assertTrue(v.tick(20_000, false, true, true).isEmpty())
        assertNull(v.takeAwayNoteMs())
    }

    @Test fun aDeliberateStopWithIsoContinuingIsNotAnOutage() {
        val t = OffScreenTracker()
        t.visibility(false, true)
        t.tick(0, true, false, false)
        assertTrue(t.tick(1_000, false, false, false, live = false).isEmpty())
        assertTrue(t.tick(6_000, false, false, false, live = false).isEmpty())
        assertTrue(t.tick(120_000, false, false, false, live = false).isEmpty())
        assertEquals(0L, t.notSendingS(120_000))
        assertNull(t.takeAwayNoteMs())
    }

    @Test fun stoppingDuringARealOutageKeepsItsAwayTimeButAddsNone() {
        val t = OffScreenTracker()
        t.visibility(false, true)
        t.tick(0, true, false, false)
        t.tick(1_000, false, false, false)
        assertEquals(listOf(OffScreenEvent.NOT_SENDING), t.tick(6_000, false, false, false))
        t.tick(71_000, false, false, false)
        assertTrue(t.tick(300_000, false, false, false, live = false).isEmpty()) // no "on air again" either
        assertEquals(70_000L, t.takeAwayNoteMs())
    }

    @Test fun callAndQualityTransitionsWhileAway() {
        val t = OffScreenTracker()
        t.visibility(false, true)
        t.tick(0, true, false, false)
        assertEquals(listOf(OffScreenEvent.MIC_TAKEN), t.tick(1_000, true, true, false))
        assertEquals(listOf(OffScreenEvent.MIC_BACK), t.tick(2_000, true, false, false))
        assertEquals(listOf(OffScreenEvent.QUALITY_LOWERED), t.tick(3_000, true, false, true))
        assertTrue(t.tick(4_000, true, false, false).isEmpty()) // stepping back up is quiet
        assertNull(t.takeAwayNoteMs()) // short gaps make no note
    }
}
