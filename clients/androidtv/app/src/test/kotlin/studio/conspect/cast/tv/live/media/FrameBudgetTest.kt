package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Test

class FrameBudgetTest {
    @Test fun aShortCodecStallFitsButAllSinksShareOneDeadline() {
        var now = 1_000_000L
        val budget = FrameBudget(FrameBudget.forRate(30)) { now }
        assertEquals(66L, budget.isoWaitMs())
        now += 45_000_000L
        assertEquals(55L, budget.remainingMs())
        now += 52_500_000L
        assertEquals(2L, budget.remainingMs())
        now += 3_000_000L
        assertEquals(0L, budget.remainingMs())
    }

    @Test fun noWaitMeansNoWaitForEitherSink() {
        val budget = FrameBudget(0) { 0L }
        assertEquals(0L, budget.isoWaitMs())
        assertEquals(0L, budget.remainingMs())
    }

    @Test fun aSlowRateDoesNotMakeStopWaitForSeconds() {
        assertEquals(100L, FrameBudget.forRate(1))
        assertEquals(50L, FrameBudget.forRate(60))
    }
}
