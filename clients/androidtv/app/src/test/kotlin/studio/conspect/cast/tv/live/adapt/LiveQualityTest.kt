package studio.conspect.cast.tv.live.adapt

import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.live.adapt.QualityDecision.Reason

class LiveQualityTest {
    private val top = Rung(1920, 1080, 30)
    private val policy = QualityPolicy(QualityPolicy.ladder(top))

    private var sent = 0L
    private var lost = 0L
    /** One second of traffic: [rate] estimate, [lossPct] percent of 1000 packets lost. */
    private fun sample(rate: Long?, rttMs: Long = 40, lossPct: Int = 0): LinkSample {
        sent += 1000 - lossPct * 10; lost += lossPct * 10
        return LinkSample(rate, rttMs * 1000, sent, lost)
    }

    @Test fun ladderNeverDropsTheFrameRate() {
        assertEquals(listOf("1080p30", "720p30", "540p30", "360p30", "180p30"), policy.rungs.map(Rung::toString))
        // A 60 fps top steps to 30 only when the programme rate is known to be 30 or lower (#1156); unknown: no step.
        assertEquals(listOf("1080p60", "1080p30", "720p30", "540p30", "360p30", "180p30"),
            QualityPolicy.ladder(Rung(1920, 1080, 60), programmeFps = 30).map(Rung::toString))
        assertEquals(listOf("1080p60", "720p60", "540p60", "360p60", "180p60"),
            QualityPolicy.ladder(Rung(1920, 1080, 60)).map(Rung::toString))
        assertEquals(listOf("720p30", "540p30", "360p30", "180p30"),
            QualityPolicy.ladder(Rung(1280, 720, 30)).map(Rung::toString))
        assertTrue(QualityPolicy.ladder(Rung(3840, 2160, 30)).all { it.width % 2 == 0 })
    }

    @Test fun startsAtTopWithAudioReserved() {
        val c = LiveQualityController(policy)
        val d = c.initial()
        assertEquals(top, d.rung)
        assertEquals(96_000, d.audioBitrateBps)
        assertEquals(policy.maxBitrate(top), d.videoBitrateBps)
    }

    @Test fun bitrateFallsFirstThenResolutionAndNeverBelowFloor() {
        val c = LiveQualityController(policy)
        // Moderate congestion: budget (5M - 96k) * 0.8 = 3.92M is above the 1080p30 floor, so only bitrate moves.
        val moderate = (1..20).map { c.update(sample(rate = 5_000_000)) }
        assertTrue(moderate.any { it.reason == Reason.BITRATE_DOWN })
        assertTrue(moderate.none { it.reason == Reason.STEP_DOWN })
        assertEquals(top, c.rung)
        assertTrue(c.videoBitrateBps <= 3_923_200)
        // Collapse: the rung has to go, straight to one that fits.
        repeat(6) { c.update(sample(rate = 300_000)) }
        assertEquals(policy.rungs.last(), c.rung)
        assertTrue(c.videoBitrateBps >= 150_000)
        assertTrue(c.videoBitrateBps <= 163_200)
    }

    @Test fun oneBadSampleIsToleratedButSevereLossActsAtOnce() {
        val c = LiveQualityController(policy)
        val start = c.videoBitrateBps
        assertEquals(Reason.HOLD, c.update(sample(rate = 50_000_000, rttMs = 500)).reason)
        assertEquals(start, c.videoBitrateBps)
        assertEquals(Reason.HOLD, c.update(sample(rate = 50_000_000)).reason)
        val severe = c.update(sample(rate = 50_000_000, lossPct = 20))
        assertEquals(Reason.BITRATE_DOWN, severe.reason)
        assertTrue(severe.videoBitrateBps < start)
    }

    @Test fun recoveryIsSlowAndNeedsHeadroom() {
        val c = LiveQualityController(policy)
        repeat(30) { c.update(sample(rate = 1_000_000)) }
        val low = c.rung
        assertNotEquals(top, low)
        // A congested second resets the run; the next seven good seconds are not enough to climb.
        c.update(sample(rate = 1_000_000, rttMs = 900))
        c.update(sample(rate = 1_000_000, rttMs = 900))
        val atLow = c.rung to c.videoBitrateBps
        repeat(7) { assertEquals(Reason.HOLD, c.update(sample(rate = 100_000_000)).reason) }
        assertEquals(atLow, c.rung to c.videoBitrateBps)
        // Plenty of bandwidth: eventually back at the top rung, at most its max bitrate.
        repeat(600) { c.update(sample(rate = 100_000_000)) }
        assertEquals(top, c.rung)
        assertEquals(policy.maxBitrate(top), c.videoBitrateBps)
    }

    @Test fun failedProbationBacksOffExponentially() {
        val c = LiveQualityController(policy)
        repeat(30) { c.update(sample(rate = 2_000_000)) }
        // Find the first upward move with ample bandwidth, then hit congestion right after it.
        var waits = ArrayList<Int>()
        repeat(3) {
            var n = 0
            while (true) {
                n++
                val r = c.update(sample(rate = 100_000_000)).reason
                if (r == Reason.BITRATE_UP || r == Reason.STEP_UP) break
                check(n < 1000)
            }
            waits += n
            assertNotEquals(Reason.HOLD, c.update(sample(rate = 100_000_000, rttMs = 900)).reason)
        }
        assertTrue("waits grow: $waits", waits[1] > waits[0] && waits[2] > waits[1])
    }

    @Test fun missingStatisticsHoldRatherThanGuess() {
        val c = LiveQualityController(policy)
        repeat(50) { assertEquals(Reason.HOLD, c.update(LinkSample(null, null, null, null)).reason) }
        assertEquals(top, c.rung)
    }

    @Test fun externalCapAppliesAtOnceAndBlocksClimbing() {
        val c = LiveQualityController(policy)
        c.externalCap = Rung(1280, 720, 30)
        assertEquals(Reason.EXTERNAL_CAP, c.update(sample(rate = 100_000_000)).reason)
        assertEquals(Rung(1280, 720, 30), c.rung)
        repeat(200) { c.update(sample(rate = 100_000_000)) }
        assertEquals(Rung(1280, 720, 30), c.rung)
        c.externalCap = null
        repeat(200) { c.update(sample(rate = 100_000_000)) }
        assertEquals(top, c.rung)
    }

    @Test fun counterResetDoesNotLookLikeLoss() {
        val c = LiveQualityController(policy)
        c.update(LinkSample(50_000_000, 40_000, 10_000, 0))
        // Transport redial: counters restart lower. Must not be read as negative or huge loss.
        assertEquals(Reason.HOLD, c.update(LinkSample(50_000_000, 40_000, 100, 0)).reason)
        assertEquals(Reason.HOLD, c.update(LinkSample(50_000_000, 40_000, 1_100, 0)).reason)
    }
}
