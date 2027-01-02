package studio.conspect.cast.tv.live.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.service.BatteryWarning

/** Lead (on 902ba909): the cross is keyed on the kind of note; serious notes come back when they get worse. */
class BannerDismissalTest {
    private fun facts(lowLight: String? = null, battery: Int? = null, refusal: String? = null) =
        ScreenFacts(LivePhase.SENDING, camera = true, micWanted = true, muted = false, inCall = false, iso = false,
            returnOn = true, readiness = emptyList(), lowLight = lowLight,
            batteryWarning = battery?.let(BatteryWarning::screenText), refusal = refusal)

    /** What the screen shows over a series of states, the cross pressed where [press] says. */
    private fun run(states: List<ScreenFacts>, press: Set<Int>): List<Boolean> {
        var d = LiveScreenModel.Dismissal(null)
        return states.mapIndexed { i, f ->
            val key = LiveScreenModel.screen(f).bannerKey
            d = d.next(key)
            val shown = !d.hides(key) && key != null
            if (i in press && shown) d = LiveScreenModel.Dismissal(key)
            shown
        }
    }

    @Test fun aSlowCameraStaysAwayWhileItsNumberDriftsAndComesBackAfterItEnded() {
        val states = listOf(facts("Camera is slow: 26 fps"), facts("Camera is slow: 24 fps"), facts("Camera is slow: 27 fps"),
            facts(), facts("Camera is slow: 25 fps"))
        assertEquals(listOf(true, false, false, false, true), run(states, press = setOf(0)))
    }

    @Test fun aDismissedBatteryWarningShowsAgainAtEachNewBand() {
        val states = listOf(15, 14, 12, 10, 9, 5, 1).map { facts(battery = it) }
        // Dismissed at 15 %: hidden at 14 and 12, shown at 10; dismissed again: hidden at 9, shown at 5 and at 1.
        assertEquals(listOf(true, false, false, true, false, true, true), run(states, press = setOf(0, 3)))
        assertEquals(15, LiveScreenModel.batteryBand(BatteryWarning.screenText(12)))
        assertEquals(1, LiveScreenModel.batteryBand(BatteryWarning.screenText(1)))
    }

    @Test fun aRefusalOfAnotherPartShowsAgain() {
        val picture = "Studio refused the picture · sound only · trying again · format not accepted"
        val sound = "Studio refused the sound · picture only · trying again · format not accepted"
        val shown = run(listOf(facts(refusal = picture), facts(refusal = picture), facts(refusal = sound)), press = setOf(0))
        assertEquals(listOf(true, false, true), shown)
        assertTrue(LiveScreenModel.Dismissal("x").hides("x")); assertFalse(LiveScreenModel.Dismissal("x").hides(null))
    }
}
