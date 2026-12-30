package studio.conspect.cast.tv.live.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.service.Ask
import studio.conspect.cast.tv.live.service.Check
import studio.conspect.cast.tv.live.service.CheckState
import studio.conspect.cast.tv.live.service.Facts
import studio.conspect.cast.tv.live.service.PermissionAsk
import studio.conspect.cast.tv.live.service.Readiness

/** Lead (#1070): no readiness fix is a dead tap; notifications turned off in settings are seen on every API. */
class ReadinessFixTest {
    private val f = Facts(wantCamera = true, wantMic = true, wantIso = false, camera = true, mic = true, notifications = null,
        batteryExempt = true, dataSaverBlocks = false, backgroundDataOff = null, manufacturer = "google",
        batteryPercent = 80, charging = false, freeBytes = Long.MAX_VALUE)

    /** The four cases lead named, in order: never asked, denied once, denied for good, granted in settings and back. */
    @Test fun allowPromptsUntilDeniedForGoodThenOpensSettings() {
        // Never asked: Android says "no rationale", which must not send the person to settings.
        assertEquals(Ask.PROMPT, PermissionAsk.of(granted = false, askedBefore = false, rationale = false))
        // Denied once: Android offers a rationale; the prompt shows again.
        assertEquals(Ask.PROMPT, PermissionAsk.of(granted = false, askedBefore = true, rationale = true))
        // Denied for good: no prompt would show, so the app's settings open.
        assertEquals(Ask.SETTINGS, PermissionAsk.of(granted = false, askedBefore = true, rationale = false))
        // Granted in settings and back: nothing to ask, and the row reads OK at once.
        assertNull(PermissionAsk.of(granted = true, askedBefore = true, rationale = false))
        val rows = Readiness.rows(f.copy(camera = false))
        assertEquals(CheckState.MISSING, rows.single { it.check == Check.CAMERA }.state)
        assertEquals(CheckState.OK, Readiness.rows(f).single { it.check == Check.CAMERA }.state)
    }

    @Test fun cameraDenialOffersMicOnlyOnlyWhenMicIsSelected() {
        assertEquals(true, PermissionAsk.cameraForStart(true, false, false, true))
        assertEquals(false, PermissionAsk.cameraForStart(true, false, true, true))
        assertEquals(true, PermissionAsk.cameraForStart(true, false, true, false))
        assertEquals(true, PermissionAsk.cameraForStart(true, true, true, true))
        assertEquals(false, PermissionAsk.cameraForStart(false, true, true, true))
    }

    @Test fun belowThirteenNotificationsOffInSettingsIsARowWithSettings() {
        val off = Readiness.rows(f.copy(notificationsShown = false))
        val row = off.single { it.check == Check.NOTIFICATIONS }
        assertEquals(CheckState.MISSING, row.state)
        val item = ReadinessList.items(off).first.single { it.check == Check.NOTIFICATIONS }
        assertEquals("Off in Settings", item.state)
        assertEquals(listOf(Fix.NOTIFICATION_SETTINGS), item.fixes.map { it.first })
        assertTrue(item.why!!.contains("battery"))
        assertEquals(CheckState.OK, Readiness.rows(f.copy(notificationsShown = true)).single { it.check == Check.NOTIFICATIONS }.state)
        // Unknown below 13: no row, as before.
        assertTrue(Readiness.rows(f).none { it.check == Check.NOTIFICATIONS })
    }

    @Test fun onThirteenGrantedButTheAlertChannelOffIsStillOff() {
        val f13 = f.copy(notifications = true, notificationsShown = false)
        val item = ReadinessList.items(Readiness.rows(f13)).first.single { it.check == Check.NOTIFICATIONS }
        assertEquals(listOf(Fix.NOTIFICATION_SETTINGS), item.fixes.map { it.first })
        // Not granted: the grant first (the prompt or settings, by the rule above).
        val no = ReadinessList.items(Readiness.rows(f13.copy(notifications = false))).first.single { it.check == Check.NOTIFICATIONS }
        assertEquals(listOf(Fix.GRANT_NOTIFICATIONS), no.fixes.map { it.first })
        assertEquals(CheckState.OK, Readiness.rows(f13.copy(notificationsShown = true)).single { it.check == Check.NOTIFICATIONS }.state)
    }

    /** A warning, never a block: going live stays one tap with notifications off. */
    @Test fun notificationsOffNeverBlocksGoingLive() {
        val rows = Readiness.rows(f.copy(notificationsShown = false))
        assertTrue(!Readiness.blocksTrack(rows, Check.CAMERA) && !Readiness.blocksTrack(rows, Check.MICROPHONE))
        val idle = ScreenFacts(LivePhase.IDLE, camera = true, micWanted = true, muted = false, inCall = false, iso = false,
            returnOn = true, readiness = rows)
        assertTrue(LiveScreenModel.screen(idle).buttons.single { it.slot == Slot.GO_LIVE }.enabled)
    }
}
