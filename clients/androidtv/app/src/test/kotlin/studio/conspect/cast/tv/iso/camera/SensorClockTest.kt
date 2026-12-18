package studio.conspect.cast.tv.iso.camera

import java.io.File
import org.junit.Assert.*
import org.junit.Test

class SensorClockTest {
    private val samples = SensorSamples()

    @Test fun noObservationMeansNoInventedClock() {
        samples.observe(10)
        samples.start(false, 100)
        samples.stop(200)
        assertNull(samples.snapshot)
        assertNull(IsoResult(File("clip.mp4"), IsoReason.ERROR, false).clock)
    }

    @Test fun strictGapThresholdAndNonIncreasingTimesPreserveObservationOrder() {
        samples.start(false, 500)
        listOf(1L, 50_000_001L, 100_000_002L, 100_000_002L, 40L).forEach(samples::observe)
        samples.stop(600)
        assertEquals(SensorClock(false, 1, 40, 5, 1, 2, 500, 600), samples.snapshot)
    }

    @Test fun detachFreezesClockBeforeLateFramesAndWholeSessionStop() {
        samples.start(true, 1_000)
        samples.observe(1_005)
        samples.stop(1_010)
        val detached = samples.snapshot
        samples.observe(1_011)
        samples.stop(2_000)
        assertSame(detached, samples.snapshot)
        assertEquals(SensorClock(true, 1_005, 1_005, 1, 0, 0, 1_000, 1_010), detached)
    }

    @Test fun recordingContinuesAcrossLiveRemovalWithoutResettingCounters() {
        samples.start(false, 1_000)
        repeat(100_000) { samples.observe(it * 33_333_333L) }
        samples.stop(3_333_333_301_000)
        assertEquals(100_000L, samples.snapshot?.frames)
        assertEquals(0L, samples.snapshot?.gaps)
        assertEquals(0L, samples.snapshot?.regressions)
    }
}
