package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead: iso=true only while bytes on disk grow; 3 s without growth is a problem, said once, cleared by growth. */
class IsoGrowthTest {
    @Test fun growingIsRecordingAndThreeSecondsFlatIsOneStall() {
        val g = IsoGrowth(0)
        assertFalse(g.sample(1_000, 100)); assertFalse(g.sample(2_000, 200))
        assertFalse(g.sample(3_000, 200)); assertFalse(g.sample(4_000, 200))
        assertTrue(g.sample(5_000, 200)); assertTrue(g.stalled)
        assertFalse("said once", g.sample(6_000, 200))
        assertFalse(g.sample(7_000, 300)); assertFalse(g.stalled)
        val starts = (8..20).count { g.sample(it * 1_000L, 300) }
        assertEquals(1, starts)
    }

    @Test fun aTakeThatNeverWritesStallsToo() {
        val g = IsoGrowth(0)
        assertFalse(g.sample(1_000, 0))
        assertFalse(g.sample(2_000, 0))
        assertTrue(g.sample(3_000, 0))
    }
}
