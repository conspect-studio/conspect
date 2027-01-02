package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

class PartRestarterTest {
    @Test fun restartsAtOnceThenBacksOffNeverGivesUpAndForgivesAHealthyRun() {
        val r = PartRestarter(healthyMs = 30_000, ladderMs = longArrayOf(0, 500, 1_000, 5_000))
        assertEquals(listOf(0L, 500L, 1_000L, 5_000L, 5_000L, 5_000L), (0 until 6).map { r.failed(it.toLong()) })
        r.started(100)
        assertEquals(0L, r.failed(100 + 30_000))
        r.started(40_000)
        assertEquals(500L, r.failed(40_001))
    }
}
