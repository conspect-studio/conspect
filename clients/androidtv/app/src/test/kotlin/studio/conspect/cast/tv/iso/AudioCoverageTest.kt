package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Test

class AudioCoverageTest {
    private fun observed(first: Long, count: Int, span: Long, videoLast: Long = 4_743_400L): Boolean {
        val coverage = AudioCoverage()
        coverage.video(0)
        coverage.video(videoLast)
        repeat(count) { coverage.audio(first + it * span / (count - 1)) }
        return coverage.covered()
    }

    @Test fun rejectsMeasuredLateStartAndShortTailTogether() {
        assertFalse(observed(450_000, 198, 4_213_333))
        assertFalse(observed(0, 130, 2_757_333, 4_089_167))
        assertTrue(observed(0, 202, 4_293_333, 4_528_900))
    }

    @Test fun longInteriorGapIsNotMaskedByAnEarlyStartOrLaterAudio() {
        val coverage = AudioCoverage()
        coverage.video(1_000_000)
        coverage.video(3_000_000)
        repeat(200) { if (it !in 60..95) coverage.audio(it * 21_333L) }
        assertFalse(coverage.covered())
    }

    @Test fun partialShortTakesAndBoundaryOffsets() {
        assertFalse(observed(250_000, 12, 234_667, 400_000))
        assertTrue(observed(500_000, 100, 2_112_000, 2_500_000))
        assertFalse(observed(500_001, 100, 2_112_000, 2_500_000))
    }

    @Test fun roundingEachPacketUpCannotCreateExtraAudioAcrossThirtyMinutes() {
        val coverage = AudioCoverage()
        coverage.video(1_000_000)
        coverage.video(1_801_000_000)
        repeat(40) { coverage.audio(it * 21_334L) } // wholly before the first picture
        repeat(84_350) { coverage.audio(1_450_000L + it * 21_334L) }
        repeat(40) { coverage.audio(1_801_000_000L + it * 21_334L) }
        // Rounded intervals miss 477,100 us, but the sample count is short by 533,333 1/3 us.
        assertFalse(coverage.covered())
    }

    @Test fun overlappingPacketsCannotPayForRoundingAcrossThirtyMinutes() {
        val coverage = AudioCoverage()
        coverage.video(0)
        coverage.video(1_800_000_000L)
        repeat(84_350) { coverage.audio(450_000L + it * 21_334L) }
        val tail = 450_000L + 84_349L * 21_334L
        // Distinct PTS but only two microseconds of new sound, not two full AAC packets.
        coverage.audio(tail + 1)
        coverage.audio(tail + 2)
        assertFalse(coverage.covered())
    }

    @Test fun overlappingTailCannotExtendSoundBeyondLastPictureEvenWhenMuxCountsMatch() {
        for (span in listOf(127_998L, 128_000L, 128_002L)) {
            val coverage = AudioCoverage()
            coverage.video(0)
            coverage.video(span)
            coverage.audio(0)
            coverage.audio(21_334)
            coverage.audio(span - 21_333)
            coverage.audio(span - 15_333) // entirely inside the previous packet up to the last picture
            // 2 * 21,333 1/3 + 21,333 us; only the shortest span reaches half coverage.
            assertEquals(span == 127_998L, coverage.covered())
            assertEquals(span == 127_998L, coverage.matchesMux(2, 4))
        }
    }

    @Test fun packetBarelyInsideEitherPictureBoundaryCannotSupplyAWholePacket() {
        for (leading in listOf(true, false)) {
            val coverage = AudioCoverage()
            coverage.video(1_000_000)
            coverage.video(1_801_000_000)
            if (leading) coverage.audio(978_667) // 1/3 us inside
            repeat(84_351) { coverage.audio(1_450_000L + it * 21_334L) }
            if (!leading) coverage.audio(1_800_999_999) // 1 us inside
            assertFalse(coverage.covered())
        }
    }

    @Test fun partialPacketsStillContributeAtBothEnds() {
        val coverage = AudioCoverage()
        coverage.video(10_000)
        coverage.video(90_000)
        coverage.audio(0) // 11,333 1/3 us
        coverage.audio(61_333) // 21,333 1/3 us
        coverage.audio(82_666) // 7,334 us
        assertTrue(coverage.covered())
    }

    @Test fun exactPacketBudgetAllowsNormalMicrosecondRoundingAtTheLimit() {
        val coverage = AudioCoverage()
        coverage.video(0)
        coverage.video(1_800_500_000L)
        repeat(84_375) { coverage.audio(500_000L + it * 64_000L / 3) }
        assertTrue(coverage.covered())
    }

    @Test fun rejectMissingSamplesAndRegressingAudio() {
        val coverage = AudioCoverage()
        coverage.video(0)
        coverage.video(80_000)
        assertFalse(coverage.covered())
        coverage.audio(0)
        coverage.audio(21_333)
        coverage.audio(0)
        assertFalse(coverage.covered())
    }
}
