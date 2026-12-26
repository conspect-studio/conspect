package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test
import studio.conspect.cast.tv.live.service.WatchdogStep.Companion.next

class WatchdogStepTest {
    @Test fun aRecordedExitDecidesAtOnce() {
        assertEquals(WatchdogStep.ANNOUNCE_AND_END, next(false, ExitKind.OTHER, 0))
        // USER_REQUESTED goes through checkInterrupted, which records "Stopped by you" and posts nothing.
        assertEquals(WatchdogStep.ANNOUNCE_AND_END, next(false, ExitKind.USER_REQUESTED, 300))
    }

    @Test fun withoutARecordItWaitsBrieflyThenAnnouncesWellInsideFiveSeconds() {
        assertEquals(WatchdogStep.WAIT, next(false, null, 0))
        assertEquals(WatchdogStep.WAIT, next(false, null, WatchdogStep.DECIDE_MS - 1))
        assertEquals(WatchdogStep.ANNOUNCE, next(false, null, WatchdogStep.DECIDE_MS))
        assert(WatchdogStep.DECIDE_MS + 250 < 5_000)
    }

    @Test fun aLateUserStopCorrectsTheAnnouncement() {
        assertEquals(WatchdogStep.WAIT, next(true, null, 3_000))
        assertEquals(WatchdogStep.CORRECT, next(true, ExitKind.USER_REQUESTED, 4_000))
        assertEquals(WatchdogStep.END, next(true, ExitKind.OTHER, 4_000))
        assertEquals(WatchdogStep.END, next(true, null, WatchdogStep.CORRECT_MS))
    }
}
