package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test

class RecordingMicTest {
    @Test fun recordingOnlyNeverAdmitsLiveEvenBeforeTheFirstRead() {
        val mic = MicBuffer(withIso = true, withLive = false) { null }
        assertFalse(mic.liveAllowed())
        assertTrue(mic.start())
        val samples = ShortArray(960) { 99 }
        val out = ShortArray(960)
        repeat(3) {
            assertTrue(mic.offer(samples, 960, 1L))
            assertFalse(mic.liveAllowed())
            assertNull(mic.poll(out))
            assertTrue(out.all { it == 0.toShort() })
        }
        assertEquals(99, mic.isoPeak(2L))
        assertEquals(2880L, mic.sealIso())
        assertFalse(mic.allowed())
        mic.captureEnded()
        repeat(3) {
            assertEquals(MicChunk(it * 960L, 960), mic.pollIso(out))
            assertArrayEquals(samples, out)
        }
        mic.stopIso()
        assertNull(mic.poll(out))
        assertFalse(mic.start())
    }

    @Test fun noDestinationCannotOpenSensor() {
        assertThrows(IllegalArgumentException::class.java) {
            MicBuffer(withIso = false, withLive = false) { null }
        }
    }
}
