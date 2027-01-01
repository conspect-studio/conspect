package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead: iso=true only while bytes on disk grow; 3 s without growth is a problem, said once, cleared by growth. */
class IsoGrowthTest {
    @Test fun audioOnlyGrowthCannotHideCameraLossOrClearItOnTheNextAudioFragment() {
        val g = IsoGrowth(0)
        for (t in 1..6) {
            assertEquals(t == 4, g.sample(t * 1_000L, t * 1024L, t * 50L, fragments = t, pictures = 2L))
            assertEquals(t >= 4, g.stalled)
        }
        assertFalse(g.sample(7_000, 7168, 350, fragments = 7, pictures = 3L))
        assertFalse(g.stalled)
        assertTrue(g.pictureLost)
    }

    @Test fun repeatedReopensCannotEraseAnUnresolvedWriteAlarm() {
        repeat(12) {
            val g = IsoGrowth(0, recovering = true)
            assertTrue(g.stalled)
            assertFalse(g.sample(1_000, 100, 3)) // header and buffered samples in the same tick
            assertTrue(g.stalled)
            assertFalse(g.sample(2_000, 100, 5)) // buffered samples only
            assertTrue(g.stalled)
            assertFalse(g.sample(3_000, 500, 10)) // bytes written, sync not yet complete
            assertTrue(g.stalled)
            assertFalse(g.sample(4_000, 500, 10, fragments = 1))
            assertFalse(g.stalled)
            assertTrue(g.sample(6_000, 500, 10)) // a later independent failure alerts again
        }
    }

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

    @Test fun aTakeThatNeverWritesStallsAfterTheStartGrace() {
        val g = IsoGrowth(0)
        for (t in 1..9) assertFalse(g.sample(t * 1_000L, 0))
        assertTrue(g.sample(10_000, 0))
    }

    /** Run 51904479070: at 2-4 fps the file stays its 1162-byte header until the next keyframe cuts a fragment. */
    @Test fun aHealthyLowRateTakeBetweenFragmentsIsNotAStall() {
        val g = IsoGrowth(0)
        assertFalse(g.sample(1_000, 1_162, 10))
        for (t in 2..9) assertFalse("t=$t", g.sample(t * 1_000L, 1_162, 10L + t * 8))
        assertFalse(g.sample(10_000, 400_000, 90)); assertFalse(g.stalled)
    }

    @Test fun aWriterThatStopsTakingSamplesIsAStallInThreeSeconds() {
        val g = IsoGrowth(0)
        assertFalse(g.sample(1_000, 1_162, 10)); assertFalse(g.sample(2_000, 1_162, 20))
        assertFalse(g.sample(3_000, 1_162, 20)); assertFalse(g.sample(4_000, 1_162, 20))
        assertTrue(g.sample(5_000, 1_162, 20))
        assertFalse("said once", g.sample(6_000, 1_162, 20))
    }

    @Test fun aWriterThatTakesSamplesButNeverReachesTheDiskIsAStallAfterTheFlushLimit() {
        val g = IsoGrowth(0)
        val stalls = (1..12).filter { g.sample(it * 1_000L, 1_162, it * 10L) }
        assertEquals("10 s after the header reached the disk", listOf(11), stalls)
    }
}
