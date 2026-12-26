package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead (#1070): Switch is a basic function; one camera offers no switch; the configured rate is kept. */
class CameraChoiceTest {
    private val phone = listOf(Cam("1", front = true), Cam("0", front = false), Cam("2", front = false))

    @Test fun theBackCameraFirstElseTheFirstListed() {
        assertEquals("0", CameraChoice.initial(phone))
        assertEquals("1", CameraChoice.initial(listOf(Cam("1", true))))
        assertNull(CameraChoice.initial(emptyList()))
    }

    @Test fun aSwitchGoesToTheOtherSideAndBack() {
        assertEquals("1", CameraChoice.next(phone, "0"))
        assertEquals("0", CameraChoice.next(phone, "1"))
        assertEquals("1", CameraChoice.next(phone, "2"))
        // An unknown current camera: the back one.
        assertEquals("0", CameraChoice.next(phone, "9"))
    }

    @Test fun twoCamerasOnOneSideStillSwitch() {
        val two = listOf(Cam("0", false), Cam("2", false))
        assertEquals("2", CameraChoice.next(two, "0"))
        assertEquals("0", CameraChoice.next(two, "2"))
    }

    @Test fun oneCameraHasNoSwitch() {
        val one = listOf(Cam("0", false))
        assertFalse(CameraChoice.switchable(one))
        assertFalse(CameraChoice.switchable(emptyList()))
        assertTrue(CameraChoice.switchable(phone))
        assertEquals("0", CameraChoice.next(one, "0"))
        assertNull(CameraChoice.next(emptyList(), "0"))
    }

    @Test fun theRateRangeKeepsTheConfiguredRate() {
        assertEquals(30 to 30, CameraChoice.fpsRange(listOf(15 to 30, 30 to 30, 7 to 30), 30))
        // No fixed range: the range ending at the rate with the highest floor (never one that may go lower than needed).
        assertEquals(24 to 30, CameraChoice.fpsRange(listOf(7 to 30, 24 to 30, 15 to 60), 30))
        // Nothing ends at the rate: the narrowest containing it.
        assertEquals(15 to 60, CameraChoice.fpsRange(listOf(7 to 120, 15 to 60), 30))
        assertNull(CameraChoice.fpsRange(listOf(7 to 24), 30))
    }

    @Test fun onlySizesTheCameraGivesAtTheRate() {
        val sizes = listOf(1920 to 1080, 1280 to 720, 640 to 480)
        val slow = mapOf((1920 to 1080) to 50_000_000L) // 20 fps at most
        val able = CameraChoice.atRate(sizes, { slow[it] ?: 33_333_333L }, 30)
        assertEquals(listOf(1280 to 720, 640 to 480), able)
        // A camera that says nothing (0) counts as able; one able at no size at all keeps its list.
        assertEquals(sizes, CameraChoice.atRate(sizes, { 0L }, 30))
        assertEquals(sizes, CameraChoice.atRate(sizes, { 100_000_000L }, 30))
    }

    @Test fun theChosenCameraOutlivesTheProcess() {
        val i = LiveIntent("e", "o", camera = true, mic = true, iso = false, returnOn = true, startedAtMs = 1, cameraId = "1")
        assertEquals("1", LiveIntent.parse(i.toJson())?.cameraId)
        assertNull(LiveIntent.parse(i.copy(cameraId = null).toJson())?.cameraId)
    }

    @Test fun noSizeAtTheRateTakesTheFastestAndSaysSo() {
        val sizes = listOf(1920 to 1080, 1280 to 720, 640 to 480)
        val ns = mapOf((1920 to 1080) to 66_666_666L, (1280 to 720) to 40_000_000L, (640 to 480) to 40_000_000L)
        val r = CameraChoice.sizesForRate(sizes, { ns.getValue(it) }, 30)
        assertEquals(listOf(1280 to 720, 640 to 480), r.sizes)
        assertEquals(false, r.reached)
        assertEquals(true, CameraChoice.sizesForRate(sizes, { 33_333_333L }, 30).reached)
        assertEquals(r.sizes, CameraChoice.atRate(sizes, { ns.getValue(it) }, 30))
    }

    @Test fun onlyBackwardCompatibleCamerasWithAYuvOutputAreListed() {
        val bc = CameraChoice.BACKWARD_COMPATIBLE
        assertEquals(true, CameraChoice.usable(intArrayOf(bc, 1), 12))
        assertEquals(false, CameraChoice.usable(intArrayOf(8), 12))     // depth only
        assertEquals(false, CameraChoice.usable(intArrayOf(bc), 0))     // no YUV_420_888 size
        assertEquals(false, CameraChoice.usable(null, 12))              // unreadable
    }

    /** Lead (#1156): exact range, else the exposure cap with MANUAL_SENSOR, else the highest floor and say low light. */
    @Test fun theRatePlanKeepsTheRateInThatOrder() {
        assertEquals(CameraChoice.RatePlan(30 to 30, null, false), CameraChoice.ratePlan(listOf(15 to 30, 30 to 30), 30, manualSensor = true))
        assertEquals(CameraChoice.RatePlan(7 to 30, 33_333_333L, false), CameraChoice.ratePlan(listOf(15 to 30, 7 to 30), 30, manualSensor = true))
        assertEquals(CameraChoice.RatePlan(15 to 30, null, true), CameraChoice.ratePlan(listOf(15 to 30, 7 to 30), 30, manualSensor = false))
        assertEquals(CameraChoice.RatePlan(30 to 30, null, true), CameraChoice.ratePlan(listOf(7 to 24), 30, manualSensor = false))
        assertEquals("Camera is slow: 15 fps", CameraChoice.slowCamera(15.4, 30, exposureNs = null))
        assertNull(CameraChoice.slowCamera(28.0, 30, exposureNs = null))
    }
}
