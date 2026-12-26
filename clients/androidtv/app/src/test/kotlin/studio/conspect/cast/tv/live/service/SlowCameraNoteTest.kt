package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** Lead (run 51983225529): "Camera is slow", light only from the exposure, and never for a short dip. */
class SlowCameraNoteTest {
    @Test fun theWordsSayOnlyWhatTheAppKnows() {
        assertEquals("Camera is slow: 26 fps", CameraChoice.slowCamera(26.4, 30, exposureNs = 10_000_000))
        assertEquals("Camera is slow: 20 fps", CameraChoice.slowCamera(20.0, 30, exposureNs = null))
        // The exposure fills the frame period (>= 0.9 x 33.3 ms): the camera cannot be faster, the light is why.
        assertEquals("Camera is slow: 20 fps · low light", CameraChoice.slowCamera(20.0, 30, exposureNs = 40_000_000))
        assertNull(CameraChoice.slowCamera(27.5, 30, exposureNs = 50_000_000))
    }

    @Test fun aShortDipIsNotSaidAndTheLineGoesWhenTheRateIsBack() {
        val n = SlowCameraNote(30)
        assertNull(n.period(20.0, null, 5_000))        // one slow period: 5 s
        assertEquals("Camera is slow: 21 fps", n.period(21.0, null, 10_000)) // two in a row: 10 s
        assertNull(n.period(30.0, null, 15_000))        // back at the rate: gone at once
        assertNull(n.period(20.0, null, 20_000))        // a new dip starts again from zero
        assertNull(n.period(29.0, null, 25_000))
        assertNull(n.period(20.0, null, 30_000))
    }
}
