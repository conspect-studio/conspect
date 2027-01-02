package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

class ForegroundPlanTest {
    private val i = LiveIntent("e", "o", camera = true, mic = true, iso = false, returnOn = true, startedAtMs = 1)

    /** Lead: every startForegroundService start keeps the promise; only a granted start gets the capture types. */
    @Test fun onlyAGrantedStartIsTyped() {
        assertEquals(ForegroundPlan.Typed, ForegroundPlan.of(i, camera = true, mic = true))
        assertEquals(ForegroundPlan.PromiseOnly(ForegroundPlan.NOTHING), ForegroundPlan.of(null, camera = true, mic = true))
        assertEquals(ForegroundPlan.PromiseOnly(ForegroundPlan.CAMERA_OFF), ForegroundPlan.of(i, camera = false, mic = true))
        assertEquals(ForegroundPlan.PromiseOnly(ForegroundPlan.MIC_OFF), ForegroundPlan.of(i, camera = true, mic = false))
        // A broadcast without the mic does not need it.
        assertEquals(ForegroundPlan.Typed, ForegroundPlan.of(i.copy(mic = false), camera = true, mic = false))
    }
}
