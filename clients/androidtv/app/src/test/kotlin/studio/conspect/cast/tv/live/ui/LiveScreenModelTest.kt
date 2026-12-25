package studio.conspect.cast.tv.live.ui

import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.live.service.Check
import studio.conspect.cast.tv.live.service.CheckRow
import studio.conspect.cast.tv.live.service.CheckState

class LiveScreenModelTest {
    private val three = listOf(CheckRow(Check.BATTERY_EXEMPTION, CheckState.MISSING), CheckRow(Check.MAKER_BATTERY, CheckState.ADVICE),
        CheckRow(Check.BACKGROUND_DATA, CheckState.MISSING), CheckRow(Check.CAMERA, CheckState.OK))
    private val idle = ScreenFacts(LivePhase.IDLE, camera = true, micWanted = true, muted = false, inCall = false, iso = false,
        returnOn = true, readiness = three)

    private fun slot(s: Screen, slot: Slot) = s.buttons.single { it.slot == slot }

    @Test fun goLiveIsAlwaysOneTapAndReadinessIsOnlyAChip() {
        val s = LiveScreenModel.screen(idle)
        assertEquals("3 to check", s.readinessChip)
        assertTrue(slot(s, Slot.GO_LIVE).enabled)
        assertFalse(slot(s, Slot.GO_LIVE).hold)
        assertNull(LiveScreenModel.screen(idle.copy(readiness = emptyList())).readinessChip)
        assertNull(LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING)).readinessChip)
    }

    @Test fun onlySendingIsFilledAndConnectingTakesTheTap() {
        assertEquals(ChipStyle.FILLED, LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING)).chip.style)
        for (p in listOf(LivePhase.IDLE, LivePhase.CONNECTING, LivePhase.NOT_SENDING))
            assertNotEquals(p.name, ChipStyle.FILLED, LiveScreenModel.screen(idle.copy(phase = p)).chip.style)
        assertFalse(LiveScreenModel.screen(idle.copy(phase = LivePhase.NOT_SENDING)).chip.text.lowercase().replace("not sending", "").contains("sending"))
        assertFalse(slot(LiveScreenModel.screen(idle.copy(phase = LivePhase.CONNECTING)), Slot.GOING_LIVE).enabled)
    }

    @Test fun mutedAndInCallShareTheAmberPillAndThePictureStillGoes() {
        val muted = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, muted = true, iso = true))
        assertEquals(Chip("Sending camera", ChipStyle.FILLED, "MIC MUTED"), muted.chip)
        assertEquals("Muted for live · still recording to ISO", muted.banner)
        assertEquals("ISO only", muted.micLabel)
        val call = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, inCall = true))
        assertEquals(Chip("Sending camera", ChipStyle.FILLED, "MIC IN CALL"), call.chip)
        assertEquals("Mic in call · the picture is still being sent", call.banner)
        assertTrue(slot(call, Slot.MIC).amber); assertTrue(slot(muted, Slot.MIC).amber)
    }

    @Test fun stopLiveAndStopIsoAreTwoHoldSlots() {
        val s = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, iso = true))
        assertTrue(slot(s, Slot.STOP_LIVE).hold); assertTrue(slot(s, Slot.STOP_ISO).hold)
        val i = s.buttons.indexOfFirst { it.slot == Slot.STOP_ISO }; val l = s.buttons.indexOfFirst { it.slot == Slot.STOP_LIVE }
        assertEquals(2, l - i) // two slots apart (board r4-05)
    }

    @Test fun endedByOthersShowsTheReasonWithTheSameOneTapGoLive() {
        for (r in EndReason.entries) {
            val s = LiveScreenModel.screen(idle.copy(ended = r))
            assertNotNull(r.name, s.banner)
            assertTrue(slot(s, Slot.GO_LIVE).enabled)
        }
    }

    @Test fun at200PercentTheMeterFoldsIntoTheMicButton() {
        assertTrue(LiveScreenModel.screen(idle).meterInRow)
        assertFalse(LiveScreenModel.screen(idle.copy(fontScale = 2f)).meterInRow)
    }
}
