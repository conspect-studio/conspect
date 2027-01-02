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
        val s = EdgeController.START_MS
        assertEquals(EdgeController.Decision(1.0, false), e.decide(0, s, 0))
        assertEquals(EdgeController.Decision(1.005, false), e.decide(1, s + 120, 0))  // +120 ms: rate only
        assertEquals(EdgeController.Decision(0.995, false), e.decide(2, s - 60, 0))
        assertTrue(e.decide(3, s + 1 + 200, 0).cut)                                    // large: one cut
        assertFalse("at most one cut per 5 s", e.decide(1_000, 900, 0).cut)
        assertTrue(e.decide(5_003, 900, 0).cut)
    }

    @Test fun underrunsRaiseTheTargetFastAndCalmLowersItSlowly() {
        val e = EdgeController()
        e.underrun(0, 40, 0); e.underrun(100, 30, 120)
        assertEquals(EdgeController.START_MS + 2 * EdgeController.UNDERRUN_STEP_MS, e.targetMs)
        assertTrue(e.events().last().endsWith("stalled"))
        repeat(20) { e.underrun(200L + it, 0, 0) }
        assertEquals(EdgeController.MAX_MS, e.targetMs)
        var t = 1_000L
        var steps = 0
        while (e.targetMs > EdgeController.MIN_MS) { t += 1_000; e.decide(t, e.targetMs, 0); steps++ }
        val levels = (EdgeController.MAX_MS - EdgeController.MIN_MS) / EdgeController.SHRINK_STEP_MS
        assertTrue("shrinks slowly: $steps s", steps >= levels * 30)
    }

    /**
     * Jitter of ±60 ms around the starting level (the emulator showed ±60 ms around 180 ms): no cut, no oscillating trims, the level is held by
     * rate. The old policy cut here (bound 250).
     */
    @Test fun ordinaryJitterNeverCuts() {
        val e = EdgeController()
        val r = java.util.Random(7)
        var cuts = 0
        for (k in 0 until 60 * 47) { if (e.decide(k * 21L, EdgeController.START_MS + r.nextInt(121) - 60L, 0).cut) cuts++ }
        assertEquals(0, cuts)
        assertTrue(e.events().isEmpty())
    }

    /**
     * 30 min of drift held by rate: the sender's clock is 0.3 % fast, the controller plays 0.5 % fast or slow. The DAC
     * position (frames) maps to media time with no rate term, the extrapolation to now uses the rate, and the computed
     * ahead must equal the true ahead every step: no creep.
     */
    @Test fun theAudiblePositionMapHoldsUnderRateCorrectionFor30Minutes() {
        val sr = 48_000
        val e = EdgeController()
        var dacFrames = 0.0          // frames the DAC consumed
        var newestUs = 180_000.0     // newest received media time; starts 180 ms ahead
        var rate = 1.0
        var maxErr = 0L
        val stepMs = 21L
        for (k in 0 until (30 * 60_000 / stepMs).toInt()) {
            dacFrames += sr * stepMs / 1000.0 * rate
            newestUs += stepMs * 1000.0 * 1.003
            // The track timestamp is 8 ms old when read.
            val sinceNs = 8_000_000L
            val tsFrame = (dacFrames - sr * 0.008 * rate).toLong()
            val played = LiveEdge.mediaAt(0, 0, tsFrame, sr)
            val got = checkNotNull(LiveEdge.ahead(newestUs.toLong(), played, sinceNs, rate))
            val truth = ((newestUs - dacFrames * 1_000_000.0 / sr) / 1000).toLong()
            maxErr = maxOf(maxErr, kotlin.math.abs(got - truth))
            val d = e.decide(k * stepMs, got, 0)
            assertFalse("drift held by rate, never cut (k=$k, ahead=$got)", d.cut)
            rate = d.rate
        }
        assertTrue("map error $maxErr ms", maxErr <= 1)
        val endAhead = ((newestUs - dacFrames * 1_000_000.0 / sr) / 1000).toLong()
        assertTrue("held near target after 30 min: $endAhead", kotlin.math.abs(endAhead - e.targetMs) <= EdgeController.DEADBAND_MS + 5)
    }

    /** A stream restart or a leg change is not an underrun of the edge: the target does not ratchet. */
    @Test fun restartsAndLegChangesDoNotRaiseTheTarget() {
        val g = UnderrunGate(2_000); val e = EdgeController()
        g.restart(0, 0)
        if (g.counts(3, 500)) e.underrun(500, 0, 0)            // start: starved by design
        g.restart(3, 60_000)                                     // leg change (flush)
        if (g.counts(5, 60_400)) e.underrun(60_400, 0, 0)
        assertEquals(EdgeController.START_MS, e.targetMs)
        assertTrue(g.counts(6, 70_000))                          // a real one later counts
        assertFalse(g.counts(6, 70_100))                         // and only once
    }

    /** Run f386d714: one stall showed as three underruns within a second. It is one event, raising the target once. */
    @Test fun aBurstOfUnderrunsFromOneStallCountsOnce() {
        val g = UnderrunGate(2_000); g.restart(0, 0)
        assertTrue(g.counts(1, 14_800)); assertFalse(g.counts(2, 14_810)); assertFalse(g.counts(3, 14_820))
        assertTrue(g.counts(4, 15_900))
    }

    @Test fun theTrackLevelFollowsTheTarget() {
        // Lead, after run 51856589238 (a 173 ms audio-thread stall against an 80-120 ms track): the 200 ms fill.
        assertEquals(200L, LiveEdge.trackLevelMs(EdgeController.START_MS))
        assertEquals(200L, LiveEdge.trackLevelMs(150))
        assertEquals(260L, LiveEdge.trackLevelMs(360))
        assertEquals(400L, LiveEdge.trackLevelMs(EdgeController.MAX_MS))
    }

    /** Lead: three gaps in a second are three audible gaps. The meter counts every one, with its length. */
    @Test fun silenceCountsEveryGapRaw() {
        val m = SilenceMeter()
        var f = 0L; var ns = 0L
        fun step(playedMs: Long, wallMs: Long) { f += playedMs * 48; ns += wallMs * 1_000_000; m.at(f, ns, 48_000.0) }
        m.at(0, 0, 48_000.0)
        repeat(50) { step(20, 20) }                  // a second of continuous output, jitter-free
        assertEquals(0L, m.silentMs)
        step(0, 30); step(10, 40); step(0, 25)      // three gaps within ~100 ms: 30 + 30 + 25
        assertEquals(3, m.gaps); assertEquals(85L, m.silentMs)
        step(20, 23)                                 // 3 ms is timestamp jitter, not a gap
        assertEquals(3, m.gaps)
    }

    /** Lead: the renewal report states the splice's gap apart from stall gaps. */
    @Test fun gapsSplitIntoSpliceAndStall() {
        val gaps = listOf(1_000L to 20L, 5_100L to 35L, 5_900L to 10L, 7_000L to 50L, 20_000L to 99L)
        assertEquals(listOf(45L, 2L, 70L, 2L), splitGaps(gaps, listOf(5_000L), 0, 10_000))
        assertEquals(listOf(0L, 0L, 0L, 0L), splitGaps(gaps, listOf(5_000L), 10_001, 19_999))
    }
}
