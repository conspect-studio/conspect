package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Test

class SharedMuxTest {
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
