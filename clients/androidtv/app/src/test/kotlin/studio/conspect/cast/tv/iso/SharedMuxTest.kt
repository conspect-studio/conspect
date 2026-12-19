package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Test

class SharedMuxTest {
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
