package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test

class MicSealTest {
    private var denied: IsoReason? = null
    private val mic = MicBuffer(true) { denied }.also { check(it.start()) }
    private val pcm = ShortArray(960) { 17 }

    @Test fun liveFirstStopsCaptureWithoutDiscardingQueuedTail() {
        mic.stopLive()
        repeat(64) { assertTrue(mic.offer(pcm, 950)) }
        assertEquals(60800L, mic.sealIso())
        assertFalse(mic.allowed())
        mic.captureEnded()
        assertFalse(mic.offer(pcm, 20))
        repeat(64) {
            assertTrue(mic.isoAllowed())
            assertEquals(MicChunk(it * 950L, 950), mic.pollIso(pcm))
        }
        assertNull(mic.pollIso(pcm))
        mic.stopIso()
        assertFalse(mic.isoAllowed())
        assertEquals(IsoReason.STOPPED, mic.isoReason)
    }

    @Test fun isoFirstFixesOneBoundaryWhileLiveAdvances() {
        mic.offer(pcm, 111)
        assertEquals(111L, mic.sealIso())
        repeat(80) { assertTrue(mic.offer(pcm, 960)) }
        assertEquals(111L, mic.sealIso())
        mic.stopLive()
        assertFalse(mic.allowed())
        assertEquals(MicChunk(0, 111), mic.pollIso(pcm))
        assertNull(mic.pollIso(pcm))
        mic.stopIso()
        assertNull(mic.sealIso())
    }

    @Test fun denialDuringDrainPurgesAndCannotResume() {
        mic.offer(pcm, 100)
        mic.stopLive()
        mic.sealIso()
        denied = IsoReason.PERMISSION_LOST
        assertNull(mic.pollIso(pcm))
        denied = null
        assertFalse(mic.isoAllowed())
        assertEquals(IsoReason.PERMISSION_LOST, mic.isoReason)
    }

    @Test fun abortEvenAfterCaptureStopInvalidatesDrain() {
        mic.offer(pcm, 100)
        mic.sealIso()
        mic.stopLive()
        mic.stop(IsoReason.CANCELLED)
        assertNull(mic.pollIso(pcm))
        assertEquals(IsoReason.CANCELLED, mic.isoReason)
    }

    @Test fun overflowCannotBeMistakenForCleanEnd() {
        repeat(65) { mic.offer(pcm, 100) }
        assertNull(mic.sealIso())
        assertEquals(IsoReason.ERROR, mic.isoReason)
        assertTrue(mic.liveAllowed())
    }
}
