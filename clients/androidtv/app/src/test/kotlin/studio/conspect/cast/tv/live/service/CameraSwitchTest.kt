package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead (#1070): a switch that cannot start falls back with the picture kept; fast taps end on one camera. */
class CameraSwitchTest {
    private val back = Cam("0", front = false)
    private val front = Cam("1", front = true)
    private val cams = listOf(back, front)

    /** A fake camera source: opens what it is told, fails the ids in [broken], counts the opens. */
    private class FakeCameras(val broken: Set<String> = emptySet()) {
        var inUse = "0"; val opened = ArrayList<String>()
        fun open(id: String): Boolean { opened += id; inUse = id; return id !in broken }
    }

    @Test fun fiveFastTapsEndOnOneDefiniteCameraWithNoQueue() {
        val s = CameraSwitch(); val cam = FakeCameras()
        var intent = "0"
        for (t in 0L until 5) s.tap(cams, cam.inUse, t * 50)?.let { cam.open(it.id) }
        assertEquals(listOf("1"), cam.opened)
        assertTrue(s.busy)
        val d = s.frame(400)!!
        intent = d.inUse.id
        assertEquals("1", intent); assertEquals("1", cam.inUse); assertEquals(400L, d.ms)
        assertFalse(s.busy)
        // The next tap after it ends goes back.
        assertEquals(back, s.tap(cams, cam.inUse, 500))
    }

    @Test fun aCameraThatFailsToOpenReturnsToThePreviousAndSaysSo() {
        val s = CameraSwitch(); val cam = FakeCameras(broken = setOf("1"))
        val to = s.tap(cams, "0", 0)!!
        if (!cam.open(to.id)) {
            val d = s.failed(120)!!
            cam.open(d.inUse.id)
            assertFalse(d.ok)
            assertEquals("0", d.inUse.id)
        }
        assertEquals(listOf("1", "0"), cam.opened)
        assertEquals("The front camera could not start · still using the back camera", s.notice)
        assertNull(s.frame(200)) // the old camera's frames end nothing
        s.tap(cams, "0", 300)
        assertNull(s.notice) // a new tap clears it
    }

    @Test fun noFrameWithinTwoSecondsFallsBack() {
        val s = CameraSwitch()
        s.tap(cams, "0", 1_000)
        assertNull(s.tick(2_999))
        val d = s.tick(3_000)!!
        assertEquals(back, d.inUse); assertEquals(2_000L, d.ms)
        assertEquals("The front camera could not start · still using the back camera", s.notice)
        assertNull(s.tick(9_000))
    }

    @Test fun nothingToSwitchToOrAnUnknownCurrent() {
        val s = CameraSwitch()
        assertNull(s.tap(listOf(back), "0", 0))
        assertNull(s.tap(cams, "9", 0))
        assertFalse(s.busy)
        assertEquals("That camera could not start · still using this camera",
            CameraSwitch.couldNotStart(Cam("2", false), back))
    }
}
