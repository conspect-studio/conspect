package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class IsoMicContinuityTest {
    @Test fun aRestartCannotEraseAReportedFailure() {
        val mic = IsoMicContinuity()
        mic.failed()
        mic.block(0, 21_333, 10, null)
        assertTrue(mic.lost)
    }

    @Test fun captureAndArrivalGapsAreIndependent() {
        for ((stamp, arrival) in listOf(1_021_334L to 21L, 21_333L to 1_000L)) {
            val mic = IsoMicContinuity()
            mic.block(0, 21_333, 0, null)
            mic.block(stamp, 21_333, arrival, 0)
            assertTrue(mic.lost)
        }
    }

    @Test fun tailUsesStopRequestAndNotDrainCompletion() {
        for (delay in listOf(999L, 1_000L)) {
            val mic = IsoMicContinuity()
            mic.block(0, 21_333, 50, null)
            mic.stop(50 + delay)
            assertTrue(mic.lost == (delay >= 1_000))
        }
        assertTrue(IsoMicContinuity().apply { stop(20) }.lost)
    }

    @Test fun lateStartButNotJitterOrAudioBeforeVideo() {
        val mic = IsoMicContinuity()
        mic.block(100, 21_333, 50, 200)
        mic.block(21_433, 21_333, 950, 200)
        mic.stop(960)
        assertFalse(mic.lost)
        assertTrue(IsoMicContinuity().apply { block(1_000_201, 21_333, 50, 200) }.lost)
    }
}
