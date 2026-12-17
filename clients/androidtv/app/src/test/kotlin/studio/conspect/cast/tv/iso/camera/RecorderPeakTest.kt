package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test

class RecorderPeakTest {
    @Test fun noSamplingWithoutConsentStartAndContinuedAccess() {
        var reads = 0
        for (mic in listOf(false, true)) {
            val meter = RecorderPeak(mic)
            meter.poll(0, true) { ++reads }
            meter.start()
            meter.poll(250, false) { ++reads }
            if (!mic) meter.poll(500, true) { ++reads }
            meter.stop()
            meter.poll(750, true) { ++reads }
            assertNull(meter.latest(750))
        }
        assertEquals(0, reads)
    }

    @Test fun discardPrimingReadExpirePeaksAndNeverRetainOnStopOrFailure() {
        val meter = RecorderPeak(true)
        meter.start()
        meter.poll(250, true) { 0 } // MediaRecorder always returns zero on the first call
        assertNull(meter.latest(250))
        meter.poll(500, true) { 1234 }
        assertEquals(1234, meter.latest(501))
        assertNull(meter.latest(1600))
        meter.poll(1750, true) { 0 }
        assertEquals(0, meter.latest(1750))
        meter.poll(2000, true) { error("device unavailable") }
        assertNull(meter.latest(2000))
        meter.poll(2250, true) { 500 }
        meter.poll(2400, true) { 600 }
        assertEquals(600, meter.latest(2400))
        meter.poll(2500, false) { fail(); 0 }
        assertNull(meter.latest(2500))
        meter.start()
        meter.poll(2750, true) { 600 }
        meter.poll(3000, true) { 700 }
        assertEquals(700, meter.latest(3000))
        meter.stop()
        assertNull(meter.latest(3000))
    }
}
