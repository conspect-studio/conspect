package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class MediaFlowTest {
    @Test fun aMediumStopsAfterTwoSecondsWithoutANewUnit() {
        assertNull(MediaFlow.reason(true, 10_000, 12_000, "x"))
        assertEquals("x", MediaFlow.reason(true, 10_000, 12_001, "x"))
    }

    @Test fun nothingIsClaimedBeforeTheFirstUnitOrWhenNotWanted() {
        assertNull(MediaFlow.reason(true, null, 99_000, "x"))
        assertNull(MediaFlow.reason(false, 1_000, 99_000, "x"))
    }
}
