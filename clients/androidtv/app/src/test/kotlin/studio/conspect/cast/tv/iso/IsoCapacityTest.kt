package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Test

class IsoCapacityTest {
    private val floor = 72L * 1024 * 1024

    @Test fun remainingTimeExcludesStopReserveAndRoundsDown() {
        for (free in listOf(Long.MIN_VALUE, -1L, 0L, floor, floor + 1)) {
            assertEquals(0L, IsoCapacity.secondsLeft(free, microphone = false))
        }
        assertEquals(59L, IsoCapacity.secondsLeft(floor + 60 * 687500L - 1, false))
        assertEquals(60L, IsoCapacity.secondsLeft(floor + 60 * 687500L, false))
    }

    @Test fun micAddsAudioCostAndLargeVolumesNeverOverflow() {
        val bytes = floor + 60 * 705100L
        assertEquals(60L, IsoCapacity.secondsLeft(bytes, true))
        assertTrue(IsoCapacity.secondsLeft(bytes, false) > IsoCapacity.secondsLeft(bytes, true))
        assertTrue(IsoCapacity.secondsLeft(Long.MAX_VALUE, true) > 0)
    }

    /** #1070 (lead): 64 MB + 8 MB is ~13 s at 45 Mb/s; the live rig's reserve scales with its rate. */
    @Test fun reserveAndHeadroomScaleWithTheRate() {
        assertEquals(IsoCapacity.RESERVE, IsoCapacity.reserveFor(5_000_000))
        assertEquals(45_000_000L / 8 * 15, IsoCapacity.reserveFor(45_000_000))
        assertEquals(45_000_000L / 8 * 3, IsoCapacity.headroomFor(45_000_000))
        // 10 GB free at 45.256 Mb/s (HEVC 4K + AAC 256k): about 26.5 minutes after the scaled reserve and 10 % margin.
        val s = IsoCapacity.secondsLeftAt(10_000_000_000, 45_256_000)
        assertTrue("$s", s in 1_550..1_620)
        assertEquals(0, IsoCapacity.secondsLeftAt(IsoCapacity.stopAtFor(45_256_000), 45_256_000))
    }

    @Test fun activeTakeStopsAtTheActualRateCapacityFloor() {
        val rate = IsoCapacity.VIDEO_BITS.toLong() + IsoCapacity.AUDIO_BITS
        val stop = IsoCapacity.stopAtFor(rate)
        assertTrue(IsoCapacity.mustStop(stop, rate))
        assertTrue(IsoCapacity.mustStop(stop - 1, rate))
        assertFalse(IsoCapacity.mustStop(stop + 1, rate))
        val highRate = 45_256_000L
        val highFloor = IsoCapacity.stopAtFor(highRate)
        assertTrue(IsoCapacity.mustStop(highFloor, highRate))
        assertFalse(IsoCapacity.mustStop(highFloor, rate))
    }
}
