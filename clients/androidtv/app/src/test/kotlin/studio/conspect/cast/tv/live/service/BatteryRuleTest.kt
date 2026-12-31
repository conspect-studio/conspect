package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.ui.LivePhase
import studio.conspect.cast.tv.live.ui.LiveScreenModel
import studio.conspect.cast.tv.live.ui.ScreenFacts

/** Lead (#1070): battery never ends a broadcast; it warns, lowers the size (never the rate, never to sound only). */
class BatteryRuleTest {
    private val intent = LiveIntent("eng", "src", camera = true, mic = true, iso = true, returnOn = true, startedAtMs = 5)

    @Test fun everyLevelDownToZeroKeepsAPictureAndNeverEnds() {
        for (pct in 0..100) {
            val step = DeviceGovernor().target(DeviceFacts(null, pct, charging = false))
            assertTrue("$pct %: $step", step <= DeviceStep.LOWEST_RESOLUTION)
            val c = LiveController(); c.on(LiveEvent.UserStart(intent, 0))
            assertTrue(c.mode is LiveMode.Running)
        }
        assertEquals(DeviceStep.LOWER_RESOLUTION, DeviceGovernor().target(DeviceFacts(null, 15, false)))
        assertEquals(DeviceStep.LOWEST_RESOLUTION, DeviceGovernor().target(DeviceFacts(null, 10, false)))
        assertEquals(DeviceStep.LOWEST_RESOLUTION, DeviceGovernor().target(DeviceFacts(null, 1, false)))
    }

    @Test fun warnsOncePerThresholdAndWithdrawsOnCharging() {
        val w = BatteryWarning()
        assertNull(w.update(16, false)); assertNull(w.showing)
        assertEquals(15, w.update(15, false))
        assertNull(w.update(14, false)); assertEquals(14, w.showing)
        assertNull(w.update(15, false))               // flicker back up: not said again
        assertEquals(10, w.update(10, false))
        assertEquals(5, w.update(5, false))
        assertNull(w.update(1, false)); assertEquals(1, w.showing)
        assertNull(w.update(1, true)); assertNull(w.showing)   // charging: withdrawn, re-armed
        assertEquals(5, w.update(4, false))             // unplugged again at 4 %: the lowest crossed only
        assertNull(w.update(3, false))
    }

    @Test fun aDropPastSeveralThresholdsSaysOnlyTheLowest() {
        val w = BatteryWarning()
        assertEquals(5, w.update(5, false))
        assertNull(w.update(5, false))
    }

    @Test fun theScreenLineNeverCoversStopAndSaysLiveContinues() {
        val f = ScreenFacts(LivePhase.SENDING, camera = true, micWanted = true, muted = false, inCall = false, iso = false,
            returnOn = true, readiness = emptyList(), batteryWarning = BatteryWarning.screenText(5))
        val s = LiveScreenModel.screen(f)
        assertEquals("Battery 5 % · live continues until the phone switches off · plug in", s.banner)
        assertTrue(s.buttons.any { it.label == "Hold to stop live" && it.enabled })
    }

    @Test fun theAwayAlertIsHighAndSaysLiveContinues() {
        val l = NotificationModel.alert(OffScreenEvent.BATTERY_LOW, OffScreenFacts(Sending.SENDING, true, true, true, false,
            false, false, 0, true))
        assertEquals(Text.LIVE_ALERT_BATTERY_LOW, l.titleText)
        assertEquals(Priority.HIGH, l.priority)
    }

    @Test fun aSeenShutdownWithAFullBatteryIsThePhoneSwitchedOffNotBattery() {
        val c = LiveController(); c.on(LiveEvent.UserStart(intent, 0))
        val fx = c.on(LiveEvent.PhoneShutdown(batteryLow = false))
        assertTrue(fx.indexOf(LiveEffect.StopIso) < fx.indexOf(LiveEffect.StopService))
        assertTrue(LiveEffect.StopLive in fx)
        assertTrue(LiveEffect.RecordOutcome(Outcome.PHONE_OFF) in fx)
        assertFalse(LiveEffect.RecordOutcome(Outcome.ENDED_BATTERY) in fx)
    }

    @Test fun batteryIsInferredAtTheNextStartOnlyFromAStoredNearlyEmptyLevelAndAReboot() {
        val flat = intent.copy(batteryPercent = 2, charging = false)
        fun outcome(i: LiveIntent, rebooted: Boolean) = LiveController().on(LiveEvent.Restored(i, ExitKind.OTHER, rebooted))
        assertTrue(LiveEffect.RecordOutcome(Outcome.ENDED_BATTERY) in outcome(flat, rebooted = true))
        // Anything else stays "interrupted" (tap to resume): no reboot, charging, a higher or unknown level.
        for ((i, rebooted) in listOf(flat to false, flat.copy(charging = true) to true, flat.copy(batteryPercent = 20) to true,
                intent to true)) {
            val fx = outcome(i, rebooted)
            assertEquals("$i $rebooted", listOf(LiveEffect.PostInterrupted(isoOnly = false)), fx)
        }
    }

    @Test fun theStoredLevelSurvivesTheIntentFileAndOldFilesReadUnknown() {
        val i = intent.copy(batteryPercent = 3, charging = false)
        assertEquals(i, LiveIntent.parse(i.toJson()))
        val old = org.json.JSONObject(intent.toJson()).apply { remove("battery"); remove("charging") }.toString()
        assertEquals(-1, LiveIntent.parse(old)?.batteryPercent)
        assertFalse(LiveIntent.parse(old)!!.diedFlat())
    }

    @Test fun theNoteSaysWhichEnd() {
        val t0 = 1_000_000L
        assertEquals("Ended: the phone was switched off, after 30 min",
            OutcomeNote.text(OutcomeRecord(Outcome.PHONE_OFF, t0, t0 + 30 * 60_000, everSent = true), t0 + 31 * 60_000))
    }
}
