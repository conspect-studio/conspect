package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead (on 4e4a68f1): the GL path's pools before the first frame, an ISO later in its own pool, the budget. */
class GlPlanTest {
    private val live = Triple(1280, 720, 30)
    private val gb = 1L shl 30

    @Test fun withoutAnIsoOneLivePoolCoversLiveTheNextLiveAndThePreview() {
        val p = GlPlan.atStart(live, null, GlPlan.Memory(4 * gb, gb / 4, false))
        assertEquals(listOf(SlotPool(SlotPool.LIVE, 1280, 720, 7)), p.pools)
        assertEquals(SlotPool.LIVE, p.livePool); assertNull(p.isoPool)
    }

    @Test fun anIsoAtTheStartIsInTheFirstAllocationAtItsFullDepthWhenTheBudgetAllows() {
        val p = GlPlan.atStart(live, Triple(1280, 720, 30), GlPlan.Memory(4 * gb, gb / 4, false))
        assertEquals(IsoPlan.depthFor(IsoPlan.UNMEASURED_STALL_MS, 30), p.isoDepth)
        assertEquals(listOf(SlotPool.MAIN), p.pools.map { it.name })
        assertEquals(SlotPool.MAIN, p.livePool); assertEquals(SlotPool.MAIN, p.isoPool)
        assertFalse(p.overBudget)
        // Above 1080p: its own ISO pool and a live pool.
        val uhd = GlPlan.atStart(live, Triple(3840, 2160, 30), GlPlan.Memory(4 * gb, gb / 4, false))
        assertEquals(listOf(SlotPool.ISO, SlotPool.LIVE), uhd.pools.map { it.name })
        assertEquals(SlotPool.LIVE, uhd.livePool); assertEquals(SlotPool.ISO, uhd.isoPool)
        assertTrue(uhd.bytes <= IsoPlan.BUDGET_CAP)
    }

    @Test fun aSmallBudgetGivesAShallowerQueueAndNeverRefusesTheIso() {
        // 200 MB free above the threshold and the reserve: fewer than 16 slots of 2160p fit.
        val m = GlPlan.Memory(gb / 4 + IsoPlan.RESERVE + (200L shl 20), gb / 4, false)
        val p = GlPlan.atStart(live, Triple(3840, 2160, 30), m)
        assertTrue(p.isoDepth in IsoPlan.MIN_DEPTH until IsoPlan.depthFor(IsoPlan.UNMEASURED_STALL_MS, 30))
        assertTrue(p.bytes <= p.budget!!); assertFalse(p.overBudget)
        // Low memory: budget 0, the least depth, said as over budget; the take still starts.
        val low = GlPlan.atStart(live, Triple(1280, 720, 30), GlPlan.Memory(gb, gb / 4, true))
        assertEquals(IsoPlan.MIN_DEPTH, low.isoDepth); assertTrue(low.overBudget)
    }

    @Test fun anIsoLaterHasItsOwnPoolSoTheLivePoolIsNotTouched() {
        val (pool, p) = GlPlan.later(Triple(1280, 720, 30), null)
        assertEquals(SlotPool.ISO, pool.name)
        assertEquals(FrameQueues.needed(listOf(p.isoDepth)), pool.slots)
        assertEquals(IsoPlan.depthFor(IsoPlan.UNMEASURED_STALL_MS, 30), p.isoDepth) // no MemoryInfo: in doubt, full depth
    }

    @Test fun theLogWordsCarryTheReserveAndAvailBeforeAndAfter() {
        val p = GlPlan.atStart(live, null, null)
        val line = GlPlan.allocLine("start", p, GlPlan.Memory(3L shl 30, 1L shl 28, false), GlPlan.Memory(2L shl 30, 1L shl 28, false))
        assertTrue(line, line.contains("reserve_mb=512") && line.contains("avail_before_mb=3072") && line.contains("avail_after_mb=2048"))
        assertTrue(line, line.contains("still_safe=true") && line.contains("live:1280x720x7"))
        assertEquals("iso:shown=30,repeats=2,superseded=0,queued=31,dropped=1,stall_ms=120",
            GlPlan.streamWords("iso", Triple(30, 2, 0), FrameQueues.Counts(31, 30, 1, emptyList()), 40, 120))
    }
}
