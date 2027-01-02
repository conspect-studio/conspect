package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Test
import studio.conspect.cast.tv.live.media.MediaStages

class MediaStagesTest {
    /** The per-stage summary the camera's rate line carries (lead, run 775f24d0): count/avg/max ms, ticks as counts. */
    @Test fun summarisesAndClears() {
        val s = MediaStages()
        s.add("iso_copy", 4_000_000); s.add("iso_copy", 10_000_000); s.tick("iso_no_input"); s.add("live_wait", 0)
        assertEquals("iso_copy=2/7.0/10.0;iso_no_input=1;live_wait=1/0.0/0.0", s.drain())
        assertEquals("", s.drain())
    }
}
