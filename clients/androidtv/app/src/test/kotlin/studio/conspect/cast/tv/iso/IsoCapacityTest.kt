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
}
