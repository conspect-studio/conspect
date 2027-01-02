package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class MediaFlowTest {
    @Test fun onlyEnabledAndConfirmedTracksWithFreshMediaCount() {
        assertNull(MediaFlow.confirmedReason(false, false, false, null, 100, "source stalled"))
        assertEquals("not enabled for this live stream",
            MediaFlow.confirmedReason(true, false, true, 99, 100, "source stalled"))
        assertEquals("not confirmed by the studio",
            MediaFlow.confirmedReason(true, true, false, 99, 100, "source stalled"))
        assertEquals("source stalled",
            MediaFlow.confirmedReason(true, true, true, 100, 3_000, "source stalled"))
        assertEquals("source stalled",
            MediaFlow.confirmedReason(true, true, true, null, 100, "source stalled"))
        assertNull(MediaFlow.confirmedReason(true, true, true, 99, 100, "source stalled"))
    }

    @Test fun aMediumStopsAfterTwoSecondsWithoutANewUnit() {
        assertNull(MediaFlow.reason(true, 10_000, 12_000, "x"))
        assertEquals("x", MediaFlow.reason(true, 10_000, 12_001, "x"))
    }

    @Test fun nothingIsClaimedBeforeTheFirstUnitOrWhenNotWanted() {
        assertNull(MediaFlow.reason(true, null, 99_000, "x"))
        assertNull(MediaFlow.reason(false, 1_000, 99_000, "x"))
    }
}
