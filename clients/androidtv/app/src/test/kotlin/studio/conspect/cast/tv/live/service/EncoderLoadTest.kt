package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

class EncoderLoadTest {
    @Test fun slowEncoderStepsDownOnceThenLiftsAfterAMinuteOfKeepingUp() {
        val e = EncoderLoad()
        assertEquals(DeviceStep.FULL, e.second(1, 30, DeviceStep.FULL)) // 3 % refused: fine
        assertEquals(DeviceStep.FULL, e.second(6, 30, DeviceStep.FULL))
        assertEquals(DeviceStep.FULL, e.second(8, 30, DeviceStep.FULL))
        assertEquals(DeviceStep.LOWER_BITRATE, e.second(9, 30, DeviceStep.FULL)) // 3 of 5 seconds over 10 %
        // At the lower step the encoder keeps up: the floor holds 60 s, then lifts.
        repeat(59) { assertEquals(DeviceStep.LOWER_BITRATE, e.second(0, 30, DeviceStep.LOWER_BITRATE)) }
        assertEquals(DeviceStep.FULL, e.second(0, 30, DeviceStep.LOWER_BITRATE))
    }

    @Test fun stillTooSlowGoesOneMoreStepButNeverToAudioOnly() {
        val e = EncoderLoad()
        var step = DeviceStep.FULL
        repeat(40) { step = maxOf(step, e.second(20, 30, step)) }
        assertEquals(DeviceStep.LOWER_RESOLUTION, step)
        repeat(10) { step = maxOf(step, e.second(20, 30, step)) }
        assertEquals(DeviceStep.LOWER_RESOLUTION, step)
    }

    @Test fun governorTakesTheEncoderFloorAndReleasesItWithTheUsualHold() {
        val g = DeviceGovernor(60_000)
        val ok = DeviceFacts(0, 80, false)
        assertEquals(DeviceStep.LOWER_BITRATE, g.update(ok.copy(encoder = DeviceStep.LOWER_BITRATE), 0))
        assertEquals(DeviceStep.LOWER_BITRATE, g.update(ok, 59_000))
        assertEquals(DeviceStep.FULL, g.update(ok, 120_000))
    }
}
