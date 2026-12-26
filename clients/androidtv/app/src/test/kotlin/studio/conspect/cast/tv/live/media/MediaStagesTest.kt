package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Test

class MediaStagesTest {
    /** Lead, run 51940751639: without a camera rate line the encoder side drains and logs the stages itself. */
    @Test fun drainsWhenNoCameraLineDid() {
        var now = 0L
        val s = MediaStages { now }
        val lines = ArrayList<String>()
        s.drainIfOrphaned({ lines += it })            // first call only starts the clock
        s.add("iso_encode", 30_000_000)
        now = 5_000_000_000L; s.drainIfOrphaned({ lines += it })
        assertEquals(emptyList<String>(), lines)      // not yet orphaned
        now = 5_600_000_000L; s.drainIfOrphaned({ lines += it })
        assertEquals(listOf("stages period_ms=5600 stages=iso_encode=1/30.0/30.0"), lines)
    }

    /** With a camera its rate line drains every 5 s, so the encoder side stays silent. */
    @Test fun silentWhileTheCameraLineDrains() {
        var now = 0L
        val s = MediaStages { now }
        val lines = ArrayList<String>()
        s.drainIfOrphaned({ lines += it })
        for (t in 1..4) {
            s.add("live_copy", 1_000_000)
            now = t * 5_000_000_000L; s.drain()
            now += 1_000_000_000L; s.drainIfOrphaned({ lines += it })
        }
        assertEquals(emptyList<String>(), lines)
    }
}
