package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class EdgeControllerTest {
    /** Run cc16dc21: the steady minimum read -28895 ms (two timelines). Never acted on. */
    @Test fun implausibleAheadIsRefused() {
        assertNull(LiveEdge.ahead(newestUs = 1_000_000, playedMediaUs = 29_895_000, sincePlayedNs = 0))
        assertNull(LiveEdge.ahead(newestUs = 60_000_000, playedMediaUs = 0, sincePlayedNs = 0))     // +60 s: a jump
        assertNull(LiveEdge.ahead(newestUs = 1_000_000, playedMediaUs = 800_000, sincePlayedNs = 5_000_000_000)) // stale DAC
        assertNull(LiveEdge.ahead(newestUs = 1_000_000, playedMediaUs = 800_000, sincePlayedNs = -1))
        assertEquals(190L, LiveEdge.ahead(newestUs = 1_000_000, playedMediaUs = 800_000, sincePlayedNs = 10_000_000))
        assertEquals(-20L, LiveEdge.ahead(newestUs = 780_000, playedMediaUs = 800_000, sincePlayedNs = 0)) // a brief lead is real
    }

    @Test fun smallErrorsAreCorrectedByRateNotByCutting() {
        val e = EdgeController()
        assertEquals(EdgeController.Decision(1.0, false), e.decide(0, 180, 0))
        assertEquals(EdgeController.Decision(1.005, false), e.decide(1, 300, 0))     // +120 ms: rate only
        assertEquals(EdgeController.Decision(0.995, false), e.decide(2, 120, 0))
        assertTrue(e.decide(3, 181 + 200, 0).cut)                                      // large: one cut
        assertFalse("at most one cut per 5 s", e.decide(1_000, 900, 0).cut)
        assertTrue(e.decide(5_003, 900, 0).cut)
    }

    @Test fun underrunsRaiseTheTargetFastAndCalmLowersItSlowly() {
        val e = EdgeController()
        e.underrun(0, 40, 0); e.underrun(100, 30, 120)
        assertEquals(260L, e.targetMs)
        assertTrue(e.events().last().endsWith("stalled"))
        repeat(20) { e.underrun(200L + it, 0, 0) }
        assertEquals(EdgeController.MAX_MS, e.targetMs)
        var t = 1_000L
        var steps = 0
        while (e.targetMs > EdgeController.MIN_MS) { t += 1_000; e.decide(t, e.targetMs, 0); steps++ }
        assertTrue("shrinks slowly: $steps s", steps >= 25 * 30)
    }

    /**
     * Jitter of ±60 ms around a 180 ms level, like the emulator's: no cut, no oscillating trims, the level is held by
     * rate. The old policy cut here (bound 250).
     */
    @Test fun ordinaryJitterNeverCuts() {
        val e = EdgeController()
        val r = java.util.Random(7)
        var cuts = 0
        for (k in 0 until 60 * 47) { if (e.decide(k * 21L, 180 + r.nextInt(121) - 60L, 0).cut) cuts++ }
        assertEquals(0, cuts)
        assertTrue(e.events().isEmpty())
    }
}
