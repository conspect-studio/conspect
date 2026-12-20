package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Test

class SharedMuxTest {
    @Test fun apparentVideoEofCannotOverrideAReportedSourceFrameCount() {
        val shorter = AudioCoverage().apply {
            repeat(89) { video(it * 1_000_000L / 30) }
            repeat(141) { audio(it * 64_000L / 3) }
        }
        assertTrue(shorter.matchesMux(89, 141))
        assertTrue(accountsForAac(141, 141, 0))
        assertFalse(accountsForVideo("90", 89))
        assertFalse(accountsForVideo("90", 91))
        assertTrue(accountsForVideo("90", 90))
        for (bad in listOf("", "0", "-1", "90.0", "9223372036854775808")) {
            assertFalse(accountsForVideo(bad, 90))
        }
        // Older platforms and containers without a count retain the output audit.
        assertTrue(accountsForVideo(null, 90))
        assertFalse(accountsForVideo(null, 0))
    }

    @Test fun stagedAacMustAccountForEveryWriterPacketIncludingIntentionalTrims() {
        // An extractor ending a packet early can still pass both output counts and
        // the audio coverage tolerance. The writer saw 141 non-config packets.
        val scan = AudioCoverage().apply {
            repeat(90) { video(it * 1_000_000L / 30) }
            repeat(140) { audio(it * 64_000L / 3) }
        }
        assertTrue(scan.matchesMux(90, 140))
        assertFalse(accountsForAac(141, 140, 0))
        assertFalse(accountsForAac(141, 140, 2))
        assertTrue(accountsForAac(141, 140, 1))
        assertTrue(accountsForAac(141, 141, 0))
        assertFalse(accountsForAac(141, 0, 141))
        assertFalse(accountsForAac(141, 142, -1))
    }

    @Test fun jointlyShortenedMuxCanHaveExcellentCoverageButMustNotReplaceOriginals() {
        fun scan(pictures: Int, packets: Int) = AudioCoverage().apply {
            repeat(pictures) { video(it * 1_000_000L / 30) }
            repeat(packets) { audio(it * 64_000L / 3) }
        }
        val short = scan(60, 94)
        assertTrue(short.covered())
        assertFalse(short.matchesMux(90, 141))
        assertTrue(scan(90, 141).matchesMux(90, 141))
        for (delta in listOf(-1, 1)) {
            assertFalse(scan(90 + delta, 141).matchesMux(90, 141))
            assertFalse(scan(90, 141 + delta).matchesMux(90, 141))
        }
        // Include a written AAC packet beyond the final picture PTS in the count,
        // even though it contributes nothing to coverage of the picture span.
        assertTrue(scan(60, 94).matchesMux(60, 94))
        assertFalse(scan(60, 1).matchesMux(60, 1))
    }

    @Test fun aacLcUsesExactSampleClockNotJitteredInputChunkBoundaries() {
        val clock = AacPacketClock()
        assertEquals(500L, clock.next(500))
        assertEquals(21_833L, clock.next(14_500))
        assertEquals(43_166L, clock.next(46_500))
        assertEquals(64_500L, clock.next(64_500))
        assertEquals(7_333L, clock.maxErrorUs)
        assertTrue(clock.gapsUs > 10_000)
    }

    @Test fun doNotConcealMissingOrRepeatedPackets() {
        for (pts in listOf(0L, 42_667L, 1_000_000L)) {
            val clock = AacPacketClock()
            clock.next(0)
            assertTrue(runCatching { clock.next(pts) }.isFailure)
        }
    }

    @Test fun lateAudioKeepsObservedOffsetAndDoesNotOutlastPicture() {
        val clock = SharedMuxClock(1_000_000_000, 1_200_000_000, 3_000_000)
        assertEquals(200_000L, clock.audio(0))
        assertEquals(221_333L, clock.audio(21_333))
        assertNull(clock.audio(2_800_000))
    }

    @Test fun earlyAudioIsClippedNotShiftedToFakeAlignment() {
        val clock = SharedMuxClock(1_200_000_000, 1_000_000_000, 3_000_000)
        assertNull(clock.audio(0))
        assertEquals(1_000L, clock.audio(201_000))
    }

    @Test(expected = IllegalArgumentException::class)
    fun invalidAnchorFailsClosed() { SharedMuxClock(0, 10, 100) }
}
