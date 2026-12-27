package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class IsoInputPressureTest {
    @Test fun lastUnflushedTailIsMissingAfterKillAndBudgetsDoNotReset() {
        val trace = IsoInputPressure(50_000)
        val persisted = mutableListOf<String>()
        repeat(20) { i ->
            trace.record(i * 33_333L, 7, false)
            trace.flush(persisted::add)
        }
        assertEquals(16, persisted.size)
        trace.record(900_000, 90_000, true)
        assertTrue(persisted.none { it.contains("pts_us=900000 ") })
        trace.flush(persisted::add)
        assertEquals(17, persisted.size)
    }

    @Test fun queuedBudgetCannotHideRefusalsAndFlushHasOnlyTypedFields() {
        val trace = IsoInputPressure(50_000)
        repeat(100) { trace.record(it * 33_333L, 65_000, true) }
        repeat(100) { trace.record(3_333_300L + it * 33_333L, 17_000, false) }
        val lines = mutableListOf<String>()
        trace.flush(lines::add)
        trace.flush { fail("duplicate flush") }
        assertEquals(16, lines.count { it.startsWith("iso_input kind=refused ") })
        assertEquals(24, lines.count { it.startsWith("iso_input kind=queued ") })
        assertEquals("iso_input kind=refused pts_us=3333300 prior_queued_pts_us=3299967 elapsed_us=17000", lines.first())
        assertTrue(lines.all { it.matches(Regex("iso_input kind=(refused|queued) pts_us=\\d+ prior_queued_pts_us=-?\\d+ elapsed_us=\\d+")) })
    }

    @Test fun queuedPtsGapIsRecordedWithoutAnAdmissionDelay() {
        val trace = IsoInputPressure(50_000)
        trace.record(0, 500, true)
        trace.record(33_333, 5_000, false)
        trace.record(66_666, 500, true)
        val lines = mutableListOf<String>()
        trace.flush(lines::add)
        assertEquals("iso_input kind=queued pts_us=66666 prior_queued_pts_us=0 elapsed_us=500", lines.last())
    }
}
