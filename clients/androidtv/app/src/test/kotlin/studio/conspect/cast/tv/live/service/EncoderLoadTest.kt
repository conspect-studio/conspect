package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

class EncoderLoadTest {
    /** Run 40573703 at unlock: busy for 2–3 seconds, then keeping up. Frames drop; the step stays. */
    @Test fun aSystemStallIsASpikeNotAnOverload() {
        val e = EncoderLoad()
        val busy = listOf(23L, 38L, 0L, 0L, 1L, 3L, 0L, 0L, 0L, 0L, 0L, 0L)
        for (b in busy) assertEquals(DeviceStep.FULL, e.second(b, 30, DeviceStep.FULL))
        assertEquals(2L, e.spikes)
        // Repeated stalls 10 s apart (unlock, Home, recents): still spikes.
        repeat(5) { repeat(2) { assertEquals(DeviceStep.FULL, e.second(20, 30, DeviceStep.FULL)) }
            repeat(8) { assertEquals(DeviceStep.FULL, e.second(0, 30, DeviceStep.FULL)) } }
    }

    @Test fun aSustainedOverloadStepsDownOnceThenLiftsAfterKeepingUp() {
        val e = EncoderLoad()
        repeat(5) { assertEquals(DeviceStep.FULL, e.second(9, 30, DeviceStep.FULL)) }
        assertEquals(DeviceStep.LOWER_BITRATE, e.second(9, 30, DeviceStep.FULL)) // 6 busy seconds in 10
        repeat(29) { assertEquals(DeviceStep.LOWER_BITRATE, e.second(0, 30, DeviceStep.LOWER_BITRATE)) }
        assertEquals(DeviceStep.FULL, e.second(0, 30, DeviceStep.LOWER_BITRATE))
    }

    @Test fun stillTooSlowGoesOneMoreStepButNeverToAudioOnly() {
        val e = EncoderLoad()
        var step = DeviceStep.FULL
        repeat(60) { step = maxOf(step, e.second(20, 30, step)) }
        assertEquals(DeviceStep.LOWEST_RESOLUTION, step)
    }

    @Test fun governorTakesTheEncoderFloorAndReleasesItWithTheUsualHold() {
        val g = DeviceGovernor(60_000)
        val ok = DeviceFacts(0, 80, false)
        assertEquals(DeviceStep.LOWER_BITRATE, g.update(ok.copy(encoder = DeviceStep.LOWER_BITRATE), 0))
        assertEquals(DeviceStep.LOWER_BITRATE, g.update(ok, 59_000))
        assertEquals(DeviceStep.FULL, g.update(ok, 120_000))
    }
}
