package studio.conspect.cast.tv.live.service

import org.junit.Assert.*
import org.junit.Test

class IsoFaultRetryTest {
    @Test fun pendingIsoKeepsCameraAcrossLiveVideoTransitions() {
        assertTrue(cameraRequiredForIso(isoPresent = false, isoWanted = true))
        assertTrue(cameraRequiredForIso(isoPresent = true, isoWanted = true))
        assertFalse(cameraRequiredForIso(isoPresent = false, isoWanted = false))
    }

    @Test fun delayedRetryWaitsForCameraThenCanRunIsoOnly() {
        val retry = IsoFaultRetry()
        retry.schedule(41L, mic = true)
        assertNull(retry.takeIfReady(cameraOn = false) { true })
        assertTrue(retry.pending)
        assertEquals(41L to true, retry.takeIfReady(cameraOn = true) { it == 41L })
        assertFalse(retry.pending)
    }

    @Test fun delayedRetryReplaysWhenLiveCameraComesBack() {
        val retry = IsoFaultRetry()
        retry.schedule(52L, mic = false)
        assertNull(retry.takeIfReady(cameraOn = false) { it == 52L })
        assertTrue(retry.pending)
        assertEquals(52L to false, retry.takeIfReady(cameraOn = true) { it == 52L })
        assertFalse(retry.pending)
    }

    @Test fun cancelAndStaleGenerationCannotReplayRetry() {
        val retry = IsoFaultRetry()
        retry.schedule(7L, mic = false)
        assertNull(retry.takeIfReady(cameraOn = true) { it != 7L })
        assertFalse(retry.pending)
        retry.schedule(8L, mic = true)
        retry.cancel()
        assertNull(retry.takeIfReady(cameraOn = true) { true })
    }
}
