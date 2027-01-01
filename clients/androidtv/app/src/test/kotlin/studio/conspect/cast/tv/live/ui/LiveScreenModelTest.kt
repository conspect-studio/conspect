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

    @Test fun preLiveIsoSelectionIsNotAnOpenTake() {
        val off = slot(LiveScreenModel.screen(idle), Slot.RECORD_ISO)
        assertFalse(off.active)
        assertTrue(off.spokenLabel.contains("off"))
        val armed = LiveScreenModel.screen(idle.copy(recordIsoOnStart = true))
        val on = slot(armed, Slot.RECORD_ISO)
        assertTrue(on.active && on.enabled && !on.hold)
        assertNotEquals(off.label, on.label)
        assertTrue(on.spokenLabel.startsWith("Record ISO on"))
        assertTrue(slot(armed, Slot.GO_LIVE).enabled)
        assertTrue(slot(armed, Slot.MIC).enabled)
        assertTrue(slot(armed, Slot.SWITCH).enabled)
        assertFalse(armed.buttons.any { it.slot == Slot.STOP_ISO })
        val unavailable = slot(LiveScreenModel.screen(idle.copy(recordIsoOnStart = true, camera = false)), Slot.RECORD_ISO)
        assertFalse(unavailable.enabled || unavailable.active)
    }

    @Test fun heldLiveShowsSignInUntilTheRequirementClears() {
        val held = idle.copy(phase = LivePhase.NOT_SENDING, signInNeeded = true)
        val screen = LiveScreenModel.screen(held)
        assertEquals("Sign in to resume live", screen.chip.text)
        assertTrue(slot(screen, Slot.STOP_LIVE).enabled)
        assertEquals("Not sending · still trying", LiveScreenModel.screen(held.copy(signInNeeded = false)).chip.text)
        assertEquals("Not live · nothing sent", LiveScreenModel.screen(idle.copy(signInNeeded = true)).chip.text)
    }

    @Test fun singleTrackSourcesOnlyOfferTheirGrantedControls() {
        val mic = LiveScreenModel.screen(idle.copy(camera = false))
        assertTrue(slot(mic, Slot.GO_LIVE).enabled)
        assertFalse(slot(mic, Slot.RECORD_ISO).enabled)
        assertFalse(slot(mic, Slot.SWITCH).enabled)
        assertFalse(slot(LiveScreenModel.screen(idle.copy(camera = false, micWanted = false)), Slot.GO_LIVE).enabled)
        val video = LiveScreenModel.screen(idle.copy(micWanted = false, micAvailable = false))
        assertFalse(slot(video, Slot.MIC).enabled)
        assertTrue(slot(video, Slot.GO_LIVE).enabled)
    }

    @Test fun interruptionPreviewExplainsClosedCameraAndKeepsGoLiveAvailable() {
        val s = LiveScreenModel.screen(idle.copy(interruptionPreview = true))
        assertEquals("Camera preview is off after interruption", s.noPicture)
        assertEquals("Check your studio connection before you go live", s.info?.right)
        for (control in listOf(Slot.RECORD_ISO, Slot.SWITCH, Slot.MIC)) assertFalse(slot(s, control).enabled)
        assertTrue(slot(s, Slot.GO_LIVE).enabled)
    }

    @Test fun goLiveIsAlwaysOneTapAndReadinessIsOnlyAChip() {
        val s = LiveScreenModel.screen(idle)
        assertEquals("3 to check", s.readinessChip)
        assertTrue(slot(s, Slot.GO_LIVE).enabled)
        assertFalse(slot(s, Slot.GO_LIVE).hold)
        assertNull(LiveScreenModel.screen(idle.copy(readiness = emptyList())).readinessChip)
        assertNull(LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING)).readinessChip)
    }

    @Test fun onlySendingIsFilledAndEveryRunningPhaseCanStop() {
        assertEquals(ChipStyle.FILLED, LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING)).chip.style)
        for (p in listOf(LivePhase.IDLE, LivePhase.CONNECTING, LivePhase.NOT_SENDING))
            assertNotEquals(p.name, ChipStyle.FILLED, LiveScreenModel.screen(idle.copy(phase = p)).chip.style)
        assertFalse(LiveScreenModel.screen(idle.copy(phase = LivePhase.NOT_SENDING)).chip.text.lowercase().replace("not sending", "").contains("sending"))
        for (p in listOf(LivePhase.CONNECTING, LivePhase.SENDING, LivePhase.NOT_SENDING)) {
            val screen = LiveScreenModel.screen(idle.copy(phase = p))
            val stop = slot(screen, Slot.STOP_LIVE)
            assertTrue(p.name, stop.enabled && stop.hold && stop.primary)
            assertFalse(p.name, screen.buttons.any { it.slot == Slot.GO_LIVE })
        }
    }

    @Test fun mutedAndInCallShareTheAmberPillAndThePictureStillGoes() {
        val muted = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, muted = true, iso = true, isoWanted = true))
        assertEquals(Chip("Sending camera", ChipStyle.FILLED, "MIC MUTED", Icon.ARROW_UP), muted.chip)
        assertEquals("Muted for live · still recording to ISO", muted.banner)
        assertEquals("ISO only", muted.micLabel)
        val call = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, inCall = true))
        assertEquals(Chip("Sending camera", ChipStyle.FILLED, "MIC IN CALL", Icon.ARROW_UP), call.chip)
        assertEquals("Mic in call · the picture is still being sent", call.banner)
        val micOnly = LiveScreenModel.screen(idle.copy(phase = LivePhase.NOT_SENDING, camera = false, inCall = true))
        assertEquals("Mic in call · no mic sound is sent", micOnly.banner)
        val silent = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, camera = false, muted = true))
        assertEquals("Still live · mic silent", silent.chip.text)
        assertEquals(ChipStyle.OUTLINED, silent.chip.style)
        val lostVideo = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, muted = true, cameraStopped = "no picture"))
        assertEquals("Not sending · live video stopped", lostVideo.chip.text)
        assertTrue(slot(call, Slot.MIC).amber); assertTrue(slot(muted, Slot.MIC).amber)
    }

    @Test fun isoOnlyDoesNotOfferAMicMuteThatCannotMuteTheRecorder() {
        val stopped = LiveScreenModel.screen(idle.copy(iso = true, isoWanted = true))
        assertFalse(slot(stopped, Slot.MIC).enabled)
        assertEquals("Mic on", slot(stopped, Slot.MIC).label)
        val staleMuted = slot(LiveScreenModel.screen(idle.copy(iso = true, isoWanted = true, muted = true)), Slot.MIC)
        assertFalse(staleMuted.enabled)
        assertEquals("Mic on", staleMuted.label)
        assertFalse(staleMuted.amber)
        assertEquals(Icon.MIC, staleMuted.icon)
        assertTrue(staleMuted.active)
        // While live, mute still controls the live leg and remains available.
        assertTrue(slot(LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, iso = true, isoWanted = true)), Slot.MIC).enabled)
    }

    /** Lead, run 51890651300: the camera was dead for 30 s while the chip said "Sending camera + mic". */
    /** Lead, run 51904479070 (font 2.0): "Camera could not start" over a live picture, chip Sending, ISO and Switch
     *  off. Pictures going out is the camera's state: overlay, chip, ISO and Switch agree. */
    @Test fun aStaleCameraFailureWhilePicturesFlowShowsNothingAndKeepsSwitch() {
        val f = ScreenFacts(LivePhase.SENDING, camera = true, micWanted = true, muted = false, inCall = false, iso = false,
            returnOn = false, readiness = emptyList(), ended = null, fontScale = 2f, cameraProblem = "Camera could not start")
        val s = LiveScreenModel.screen(f)
        assertEquals(null, s.noPicture)
        assertTrue(s.chip.text.startsWith("Sending camera"))
        assertFalse(s.buttons.first { it.slot == Slot.RECORD_ISO }.enabled)
        assertTrue(s.buttons.first { it.slot == Slot.SWITCH }.enabled)
        // When pictures have really stopped, all of it says so together.
        val stopped = LiveScreenModel.screen(f.copy(cameraStopped = "Camera could not start"))
        assertEquals("Camera could not start", stopped.noPicture)
        assertTrue(stopped.chip.text.contains("camera stopped"))
        assertFalse(stopped.buttons.first { it.slot == Slot.RECORD_ISO }.enabled)
        assertFalse(stopped.buttons.first { it.slot == Slot.SWITCH }.enabled)
    }

    /** Lead (run 51904479070): "Return on" before live, "Return off" while sending. The run's lab broadcast has no
     *  return (LiveLab starts with returnOn=false and no return output): say so, never "off". */
    @Test fun aBroadcastWithoutAReturnSaysNoReturnNotOff() {
        val f = ScreenFacts(LivePhase.SENDING, camera = true, micWanted = true, muted = false, inCall = false, iso = false,
            returnOn = false, readiness = emptyList(), ended = null, returnAvailable = false)
        val b = LiveScreenModel.screen(f).buttons.first { it.slot == Slot.RETURN }
        assertEquals("No return", b.label); assertFalse(b.enabled)
        val on = LiveScreenModel.screen(f.copy(returnAvailable = true, returnOn = true)).buttons.first { it.slot == Slot.RETURN }
        assertEquals("Return on", on.label); assertTrue(on.enabled)
        val idle = LiveScreenModel.screen(f.copy(phase = LivePhase.IDLE, returnAvailable = null, returnOn = true)).buttons.first { it.slot == Slot.RETURN }
        assertEquals("Return on", idle.label); assertTrue(idle.enabled)
        val recording = f.copy(phase = LivePhase.IDLE, isoWanted = true, returnAvailable = null)
        assertFalse(slot(LiveScreenModel.screen(recording), Slot.RETURN).enabled)
    }

    @Test fun theChipFollowsWhatEachMediumReallySends() {
        val sending = idle.copy(phase = LivePhase.SENDING)
        val camDead = LiveScreenModel.screen(sending.copy(cameraStopped = "Camera could not start",
            cameraProblem = "Camera could not start"))
        assertEquals(Chip("Sending mic · camera stopped", ChipStyle.FILLED, null, Icon.ARROW_UP), camDead.chip)
        assertEquals("Camera stopped: camera could not start", camDead.banner)
        val unconfirmed = sending.copy(cameraCount = 2, cameraStopped = "not confirmed by the studio")
        val withIso = LiveScreenModel.screen(unconfirmed.copy(iso = true, isoWanted = true))
        assertEquals("Live video not sent: not confirmed by the studio", withIso.banner)
        assertTrue(slot(LiveScreenModel.screen(unconfirmed), Slot.SWITCH).enabled)
        val micDead = LiveScreenModel.screen(sending.copy(micStopped = "no sound from the microphone"))
        assertEquals("Sending camera · mic stopped", micDead.chip.text)
        val stopped = slot(micDead, Slot.MIC)
        assertEquals("Mic stopped", stopped.label)
        assertEquals(Icon.MIC_OFF, stopped.icon)
        assertFalse(stopped.active)
        val both = LiveScreenModel.screen(sending.copy(cameraStopped = "a", micStopped = "b"))
        assertEquals("Not sending · live video and mic stopped", both.chip.text)
        assertNotEquals(ChipStyle.FILLED, both.chip.style)
        // A muted mic is not "stopped": the pill says it, and its silence is not claimed either way.
        val muted = LiveScreenModel.screen(sending.copy(muted = true, cameraStopped = "a", micStopped = "b"))
        assertEquals("Not sending · live video stopped", muted.chip.text)
        assertEquals("MIC MUTED", muted.chip.pill)
        // Flowing: unchanged.
        assertEquals("Sending camera + mic", LiveScreenModel.screen(sending).chip.text)
    }

    @Test fun stopLiveAndStopIsoAreTwoHoldSlots() {
        val s = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, iso = true, isoWanted = true))
        assertTrue(slot(s, Slot.STOP_LIVE).hold); assertTrue(slot(s, Slot.STOP_ISO).hold)
        val i = s.buttons.indexOfFirst { it.slot == Slot.STOP_ISO }; val l = s.buttons.indexOfFirst { it.slot == Slot.STOP_LIVE }
        assertEquals(2, l - i) // two slots apart (board r4-05)
    }

    @Test fun liveIsoControlCannotOfferUnsupportedStartIsoAction() {
        val healthy = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, isoWanted = false))
        val isoButton = slot(healthy, Slot.RECORD_ISO)
        assertFalse(isoButton.enabled)
        assertEquals("ISO off", isoButton.label)
        assertEquals("ISO off · cannot start while live", isoButton.spokenLabel)
        assertTrue(slot(LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, isoWanted = true)), Slot.STOP_ISO).hold)
    }

    @Test fun heldIsoControlSurvivesOpeningStallAndRetryUntilOwnershipEnds() {
        val opening = LiveScreenModel.screen(idle.copy(phase = LivePhase.CONNECTING, isoWanted = true))
        val stalled = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, isoWanted = true,
            iso = false, isoProblem = "The ISO is not writing to storage"))
        val retry = LiveScreenModel.screen(idle.copy(phase = LivePhase.NOT_SENDING, isoWanted = true, iso = false))
        for (screen in listOf(opening, stalled, retry)) {
            assertFalse(slot(screen, Slot.SWITCH).enabled)
            assertEquals(LiveScreenModel.NOT_DURING_ISO, slot(screen, Slot.SWITCH).label)
            val stop = slot(screen, Slot.STOP_ISO)
            assertTrue(stop.hold)
            assertEquals("Hold to stop ISO", stop.label)
        }
        assertEquals("ISO recording not confirmed", opening.banner)
        assertEquals("The ISO is not writing to storage", stalled.banner)
    }

    @Test fun isoOnlyIdleSessionExplainsWhyGoLiveIsDisabled() {
        val screen = LiveScreenModel.screen(idle.copy(isoWanted = true))
        val go = slot(screen, Slot.GO_LIVE)
        assertFalse(go.enabled)
        assertEquals("Stop ISO to go live", go.label)
        assertTrue(slot(screen, Slot.STOP_ISO).hold)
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

    /** Lead, design gate 2: every control has a drawn icon; Go live is the larger primary with its arrow. */
    @Test fun everyControlHasAnIconAndGoLiveIsPrimary() {
        for (p in LivePhase.entries) for (iso in listOf(false, true)) {
            val s = LiveScreenModel.screen(idle.copy(phase = p, iso = iso))
            assertTrue("$p/$iso", s.buttons.all { it.icon != null })
            assertEquals(1, s.buttons.count { it.primary })
            assertNotNull(s.chip.icon); assertNotNull(s.tally?.icon)
        }
        assertEquals(Icon.ARROW_UP, slot(LiveScreenModel.screen(idle), Slot.GO_LIVE).icon)
        assertEquals(Icon.HELP, LiveScreenModel.screen(idle).tally!!.icon)
        assertEquals(Icon.MINUS_CIRCLE, LiveScreenModel.screen(idle).chip.icon)
        assertEquals(Icon.ARROW_UP, LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING)).chip.icon)
    }

    /** An empty picture never shows without its reason; Go live and ISO say why they are off. */
    @Test fun noPictureAlwaysHasAReason() {
        assertNull(LiveScreenModel.screen(idle).noPicture)
        assertEquals("Camera permission off", LiveScreenModel.screen(idle.copy(cameraProblem = "Camera permission off")).noPicture)
        val none = LiveScreenModel.screen(idle.copy(camera = false, micWanted = false))
        assertEquals("Camera off", none.noPicture)
        assertFalse(slot(none, Slot.GO_LIVE).enabled)
        assertEquals("Camera and mic off · turn one on to go live", none.info!!.right)
        assertEquals("ISO off", slot(none, Slot.RECORD_ISO).label)
        assertEquals("ISO off · requires the camera", slot(none, Slot.RECORD_ISO).spokenLabel)
        assertFalse(slot(none, Slot.RECORD_ISO).enabled)
        // Mic alone is a valid send: Go live stays on, and the row says what is sent.
        val micOnly = LiveScreenModel.screen(idle.copy(cameraProblem = "Camera in use by another app"))
        assertTrue(slot(micOnly, Slot.GO_LIVE).enabled)
        assertEquals("Mic only: camera in use by another app", micOnly.info!!.right)
    }

    @Test fun readinessLineQualityAndRec() {
        assertEquals("Ready: camera + mic", LiveScreenModel.screen(idle).info!!.right)
        val sending = LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, rttMs = 38, iso = true, isoWanted = true, sinceMs = 0, nowMs = 252_000))
        assertEquals("Round trip 38 ms", sending.info!!.right) // a number, no quality word from rtt alone
        assertEquals("REC 00:04:12", sending.rec)
        assertNull(LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING)).rec)
        assertFalse(LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING, rttMs = 400)).info!!.rightWarn)
    }

    /** "1 to check" says what it is; more than one is a count; both open the list. */
    @Test fun theReadinessChipNamesASingleItem() {
        val one = listOf(CheckRow(Check.NOTIFICATIONS, CheckState.MISSING), CheckRow(Check.CAMERA, CheckState.OK))
        assertEquals("Notifications: Off", LiveScreenModel.screen(idle.copy(readiness = one)).readinessTitle)
        assertEquals("3 to check", LiveScreenModel.screen(idle).readinessTitle)
        assertNull(LiveScreenModel.screen(idle.copy(phase = LivePhase.SENDING)).readinessTitle)
    }

    /** Lead: the battery item says what is wrong and what to do, never "Allow running in background: Battery optimised". */
    @Test fun theBatteryItemSaysWhatIsWrongAndWhatToDo() {
        val one = listOf(CheckRow(Check.BATTERY_EXEMPTION, CheckState.MISSING), CheckRow(Check.CAMERA, CheckState.OK))
        assertEquals("Android may stop your broadcast. Turn off battery optimisation",
            LiveScreenModel.screen(idle.copy(readiness = one)).readinessTitle)
    }

    /** Lead (#1070): no enabled Switch with one camera; during an ISO take the switch waits, and the button says why. */
    @Test fun switchIsOffWithOneCameraAndDuringAnIsoAndSaysWhy() {
        assertTrue(slot(LiveScreenModel.screen(idle), Slot.SWITCH).enabled)
        val one = slot(LiveScreenModel.screen(idle.copy(cameraCount = 1)), Slot.SWITCH)
        assertFalse(one.enabled); assertEquals(LiveScreenModel.ONE_CAMERA, one.label)
        val live = idle.copy(phase = LivePhase.SENDING)
        assertTrue(slot(LiveScreenModel.screen(live), Slot.SWITCH).enabled)
        val iso = slot(LiveScreenModel.screen(live.copy(iso = true, isoWanted = true)), Slot.SWITCH)
        assertFalse(iso.enabled); assertEquals(LiveScreenModel.NOT_DURING_ISO, iso.label)
        assertEquals("After ISO", LiveLayout.shortLabel(iso.label))
    }

    /** Lead (#1070): while a switch runs the button waits and says so; a fallback is said above the buttons. */
    @Test fun switchWaitsWhileSwitchingAndAFallbackIsSaid() {
        val live = idle.copy(phase = LivePhase.SENDING)
        val b = slot(LiveScreenModel.screen(live.copy(switching = true)), Slot.SWITCH)
        assertFalse(b.enabled); assertEquals(LiveScreenModel.SWITCHING, b.label); assertEquals(Icon.SPINNER, b.icon)
        val note = "The front camera could not start · still using the back camera"
        assertEquals(note, LiveScreenModel.screen(live.copy(switchNotice = note)).banner)
        assertTrue(slot(LiveScreenModel.screen(live.copy(switchNotice = note)), Slot.SWITCH).enabled)
        assertEquals(null, LiveScreenModel.screen(idle.copy(switchNotice = note)).banner)
    }

    @Test fun terminalIsoFailureIsShownWhileLiveContinues() {
        val live = idle.copy(phase = LivePhase.SENDING, isoProblem = "Not enough free space for the ISO")
        val screen = LiveScreenModel.screen(live)
        assertEquals("ISO not recording · not enough free space", screen.banner)
        assertEquals(live.isoProblem, LiveScreenModel.screen(live.copy(iso = true, isoWanted = true)).banner)
        val iso = slot(screen, Slot.RECORD_ISO)
        assertFalse(iso.enabled)
        assertEquals("ISO off", iso.label)
        assertEquals("ISO off · not enough free space · cannot start while live", iso.spokenLabel)
    }

    @Test fun isoOnlyShowsBatteryAndSoundLossWarnings() {
        val base = idle.copy(iso = true, isoWanted = true)
        assertEquals("Battery 10 % · plug in to keep recording",
            LiveScreenModel.screen(base.copy(batteryWarning = "Battery 10 % · plug in to keep recording")).banner)
        assertEquals("ISO sound has gaps · the take is kept, marked incomplete",
            LiveScreenModel.screen(base.copy(isoProblem = "ISO sound has gaps · the take is kept, marked incomplete")).banner)
    }

    @Test fun terminalIsoFailureCanBeShownWithoutALiveLeg() {
        assertEquals("ISO not recording · not enough free space",
            LiveScreenModel.screen(idle.copy(isoProblem = "Not enough free space for the ISO")).banner)
    }
}
