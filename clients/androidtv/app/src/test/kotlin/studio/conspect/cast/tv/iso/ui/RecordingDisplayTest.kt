package studio.conspect.cast.tv.iso.ui

import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.iso.IsoCapacity

class RecordingDisplayTest {
    @Test fun estimatesRoundDownAndUseAudioRateAndReserve() {
        val minute = 687500L * 60
        assertEquals("Under 1 min left", estimate(IsoCapacity.STOP_AT + minute - 1, false))
        assertEquals("About 1 min left", estimate(IsoCapacity.STOP_AT + minute, false))
        assertEquals("Under 1 min left", estimate(IsoCapacity.STOP_AT + minute, true))
        assertEquals("About 1 h 3 min left", estimate(IsoCapacity.STOP_AT + 63 * minute, false))
        assertEquals("Time estimate unavailable", estimate(null, true))
    }
}
