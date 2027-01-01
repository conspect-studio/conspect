package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead: iso=true only while bytes on disk grow; 3 s without growth is a problem, said once, cleared by growth. */
class IsoGrowthTest {
    @Test fun audioOnlyGrowthCannotHideCameraLossOrClearItOnTheNextAudioFragment() {
        val g = IsoGrowth(0)
        for (t in 1..6) {
            assertEquals(t == 4, g.sample(t * 1_000L, t * 1024L, t * 50L, fragments = t, pictures = 2L))
            assertEquals(t >= 4, g.stalled)
            assertEquals(if (t >= 4) IsoStall.CAMERA else null, g.stall)
        }
        assertFalse(g.sample(7_000, 7168, 350, fragments = 7, pictures = 3L))
        assertFalse(g.stalled)
        assertTrue(g.pictureLost)
    }

    /** What the watchdog reads each second. [offered]: bytes the encoders handed over for the file. */
    private class Take(val g: IsoGrowth) {
        var bytes = 0L; var written = 0L; var pictures = 0L; var offered = 0L
        fun tick(t: Int, camera: Boolean, mic: Boolean, disk: Boolean, cut: Boolean = true): Boolean {
            if (camera) pictures += 30
            if (camera || mic) offered += 1_000
            if (disk && (camera || mic)) { written += 30; if (cut) bytes += 1_000 }
            return g.sample(t * 1_000L, bytes, written, fragments = (bytes / 1_000).toInt(), pictures = pictures, offered = offered)
        }
    }

    /** Without a mic a stopped camera also stops the file: nothing was left for the disk to write. */
    @Test fun aCameraStopWithoutSoundIsNotAStorageFault() {
        val take = Take(IsoGrowth(0))
        for (t in 1..3) assertFalse(take.tick(t, camera = true, mic = false, disk = true))
        assertFalse(take.tick(4, camera = true, mic = false, disk = true, cut = false)) // tail waits for the next fragment
        val alerts = (5..30).filter { take.tick(it, camera = false, mic = false, disk = true) }
        assertEquals("said once", listOf(7), alerts)
        assertEquals(IsoStall.CAMERA, take.g.stall)
        assertFalse(take.tick(31, camera = true, mic = false, disk = true))
        assertNull("the camera is back", take.g.stall)
        assertTrue(take.g.pictureLost)
    }

    @Test fun aHeaderWithNoPictureEverIsTheCamera() {
        val g = IsoGrowth(0)
        for (t in 1..3) assertFalse(g.sample(t * 1_000L, 1_162, 0, pictures = 0, offered = 0))
        assertTrue(g.sample(4_000, 1_162, 0, pictures = 0, offered = 0))
        assertEquals(IsoStall.CAMERA, g.stall)
    }

    /** Pictures were handed over and never written: the disk, also once the camera stops as well. */
    @Test fun aStorageFaultIsNotRenamedWhenTheCameraStopsToo() {
        val take = Take(IsoGrowth(0))
        for (t in 1..3) assertFalse(take.tick(t, camera = true, mic = false, disk = true))
        val alerts = (4..7).filter { take.tick(it, camera = true, mic = false, disk = false) } +
            (8..20).filter { take.tick(it, camera = false, mic = false, disk = false) }
        assertEquals(listOf(6), alerts)
        assertEquals(IsoStall.STORAGE, take.g.stall)
        assertTrue(take.g.pictureLost)
    }

    @Test fun aStorageFaultDuringACameraStopTakesOverAndIsSaid() {
        val take = Take(IsoGrowth(0))
        for (t in 1..3) assertFalse(take.tick(t, camera = true, mic = true, disk = true))
        assertEquals(listOf(6), (4..6).filter { take.tick(it, camera = false, mic = true, disk = true) })
        assertEquals(IsoStall.CAMERA, take.g.stall)
        assertEquals(listOf(9), (7..9).filter { take.tick(it, camera = false, mic = true, disk = false) })
        assertEquals(IsoStall.STORAGE, take.g.stall)
        // The disk writes again and the camera is still out: no storage claim is left, and nothing is said twice.
        assertFalse(take.tick(10, camera = false, mic = true, disk = true))
        assertEquals(IsoStall.CAMERA, take.g.stall)
        assertFalse(take.tick(11, camera = true, mic = true, disk = true))
        assertNull(take.g.stall)
    }

    @Test fun aReplacementKeepsItsReasonUntilAFragmentIsWritten() {
        for (reason in IsoStall.entries) {
            val g = IsoGrowth(0, recovering = reason)
            for (t in 1..12) {
                assertFalse(g.sample(t * 1_000L, 1_162, 0, pictures = 0, offered = 0))
                assertEquals("$reason at $t", reason, g.stall)
            }
            assertFalse(g.sample(13_000, 5_000, 30, fragments = 1, pictures = 30, offered = 4_000))
            assertNull(g.stall)
        }
    }

    @Test fun repeatedReopensCannotEraseAnUnresolvedWriteAlarm() {
        repeat(12) {
            val g = IsoGrowth(0, recovering = IsoStall.STORAGE)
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
