package studio.conspect.cast.tv.live.service

import org.junit.Assert.*
import org.junit.Test

class LiveControllerTest {
    private val intent = LiveIntent("eng", "src", camera = true, mic = true, iso = true, returnOn = true, startedAtMs = 5)

    @Test fun nothingStartsWithoutTheUsersTapAndOnlyTheUserStops() {
        val c = LiveController()
        for (e in listOf(LiveEvent.ToggleMute, LiveEvent.StopAsk, LiveEvent.CallStarted, LiveEvent.CallEnded,
                LiveEvent.ResumeTap(1, 1), LiveEvent.NotificationDismissed)) {
            assertFalse(c.on(e).any { it is LiveEffect.StartMedia })
        }
        assertEquals(LiveMode.Idle, c.mode)
        val fx = c.on(LiveEvent.UserStart(intent, 10))
        assertEquals(LiveEffect.Persist(intent), fx.first())
        assertTrue(LiveEffect.StartMedia(intent) in fx && LiveEffect.Locks in fx)
        assertFalse(c.on(LiveEvent.StopAsk).any { it == LiveEffect.StopLive })
        assertTrue(c.confirmingStop)
        c.on(LiveEvent.StopCancel)
        assertTrue(c.mode is LiveMode.Running)
        // Stop all: everything ends and "Stopped by you" is recorded for the next launch.
        val stop = c.on(LiveEvent.StopAll)
        assertTrue(LiveEffect.StopLive in stop && LiveEffect.StopIso in stop && LiveEffect.ClearIntent in stop &&
            LiveEffect.ReleaseLocks in stop && LiveEffect.RecordOutcome(Outcome.STOPPED_BY_YOU) in stop)
        assertEquals(LiveMode.Ended(Outcome.STOPPED_BY_YOU), c.mode)
    }

    @Test fun swipingTheNotificationAwayRepostsItAndStopsNothing() {
        val c = LiveController()
        c.on(LiveEvent.UserStart(intent, 0))
        assertEquals(listOf(LiveEffect.Notify), c.on(LiveEvent.NotificationDismissed))
        assertTrue((c.mode as LiveMode.Running).live)
    }

    @Test fun returnToggleIsAuthoritativeIdempotentAndPersisted() {
        val c = LiveController()
        assertTrue(c.on(LiveEvent.SetReturn(false)).isEmpty())
        c.on(LiveEvent.UserStart(intent.copy(returnOn = false), 100))

        val changed = c.on(LiveEvent.SetReturn(true))
        assertEquals(listOf(LiveEffect.ReturnLive(true), LiveEffect.Persist(intent.copy(returnOn = true, iso = true, sending = true)), LiveEffect.Notify), changed)
        assertEquals(true, (c.mode as LiveMode.Running).intent.returnOn)
        assertTrue(c.on(LiveEvent.SetReturn(true)).isEmpty())
        assertEquals(listOf(LiveEffect.ReturnLive(false), LiveEffect.Persist(intent.copy(returnOn = false, iso = true, sending = true)), LiveEffect.Notify),
            c.on(LiveEvent.SetReturn(false)))

        c.on(LiveEvent.StopLiveConfirmed)
        assertTrue(c.on(LiveEvent.SetReturn(true)).isEmpty())
        val idle = LiveController()
        assertTrue(idle.on(LiveEvent.SetReturn(true)).isEmpty())
    }

    @Test fun stopIsoThenReturnTogglePersistsCurrentIsoAndSendingFlags() {
        val c = LiveController()
        c.on(LiveEvent.UserStart(intent, 100))
        c.on(LiveEvent.StopIso)
        val running = c.mode as LiveMode.Running
        assertFalse(running.iso)
        assertTrue(running.live)

        val persisted = c.on(LiveEvent.SetReturn(false)).filterIsInstance<LiveEffect.Persist>().single().intent
        assertFalse(persisted.iso)
        assertTrue(persisted.sending)
        assertFalse(persisted.returnOn)
        val saved = LiveIntentHeartbeat.stamp(persisted, nowMs = 90_000, batteryPercent = 16,
            charging = false, everSent = true)
        assertFalse(saved.iso)
        assertTrue(saved.sending)
        assertFalse(saved.returnOn)
        assertEquals(90_000L, saved.aliveAtMs)
        assertEquals(16, saved.batteryPercent)
        assertFalse(saved.charging)
        assertTrue(saved.sent)
    }

    @Test fun restoredReturnChoiceIsShownAndCanBeChangedWithoutChangingOtherIntentFields() {
        val c = LiveController()
        val restored = intent.copy(returnOn = false, aliveAtMs = 1_000)
        c.on(LiveEvent.Restored(restored, ExitKind.OTHER))
        c.on(LiveEvent.ResumeTap(nowMs = 40, wallNowMs = 1_001))
        assertFalse((c.mode as LiveMode.Running).intent.returnOn)

        val effects = c.on(LiveEvent.SetReturn(true))
        val persisted = effects.filterIsInstance<LiveEffect.Persist>().single().intent
        assertEquals(restored.copy(sending = true, returnOn = true), persisted)
        assertEquals(restored.engineId, persisted.engineId)
        assertEquals(restored.objectId, persisted.objectId)
        assertEquals(restored.iso, persisted.iso)
        assertEquals(restored.camera, persisted.camera)
        assertEquals(restored.mic, persisted.mic)
    }

    @Test fun notificationStopEndsLiveOnlyAndTheIsoHasItsOwnStop() {
        val c = LiveController()
        c.on(LiveEvent.UserStart(intent, 0))
        val fx = c.on(LiveEvent.StopLiveConfirmed)
        assertTrue(LiveEffect.StopLive in fx && LiveEffect.Cue(LiveCue.LIVE_STOPPED_ISO_CONTINUES) in fx)
        assertFalse(LiveEffect.StopIso in fx || LiveEffect.StopService in fx || LiveEffect.ClearIntent in fx)
        val r = c.mode as LiveMode.Running
        assertFalse(r.live); assertTrue(r.iso)
        assertFalse(c.micSending)
        val end = c.on(LiveEvent.StopIso)
        assertTrue(LiveEffect.StopIso in end && LiveEffect.StopService in end && LiveEffect.ClearIntent in end)
        // Without an ISO the notification's Stop ends everything.
        val d = LiveController()
        d.on(LiveEvent.UserStart(intent.copy(iso = false), 0))
        assertTrue(LiveEffect.StopService in d.on(LiveEvent.StopLiveConfirmed))
    }

    @Test fun isoStartFailureIsTerminalAndPreservesLiveOnlyWhenLiveRemains() {
        val liveAndIso = LiveController()
        liveAndIso.on(LiveEvent.UserStart(intent, 0))
        val keptLive = liveAndIso.on(LiveEvent.IsoStartFailed("Not enough free space"))
        assertTrue(LiveEffect.IsoFailure("Not enough free space") in keptLive)
        assertTrue(LiveEffect.RecordOutcome(Outcome.ISO_FAILED, "Not enough free space") in keptLive)
        assertTrue(keptLive.contains(LiveEffect.Persist(intent.copy(iso = false, sending = true))))
        assertFalse(keptLive.contains(LiveEffect.ReleaseLocks) || keptLive.contains(LiveEffect.StopService))
        assertEquals(false, (liveAndIso.mode as LiveMode.Running).iso)

        val isoOnly = LiveController()
        isoOnly.on(LiveEvent.UserStart(intent.copy(sending = false), 0))
        isoOnly.on(LiveEvent.StopLiveConfirmed)
        val stopped = isoOnly.on(LiveEvent.IsoStartFailed("Camera unavailable"))
        assertTrue(LiveEffect.ClearIntent in stopped && LiveEffect.RecordOutcome(Outcome.ISO_FAILED, "Camera unavailable") in stopped &&
            LiveEffect.ReleaseLocks in stopped && LiveEffect.StopService in stopped)
        assertTrue(LiveEffect.IsoFailure("Camera unavailable", terminal = true) in stopped)
        assertFalse(LiveEffect.RecordOutcome(Outcome.STOPPED_BY_YOU) in stopped)
        assertEquals(LiveMode.Ended(Outcome.ISO_FAILED), isoOnly.mode)

        val userStopped = LiveController()
        userStopped.on(LiveEvent.UserStart(intent, 0))
        userStopped.on(LiveEvent.StopIso)
        assertTrue(userStopped.on(LiveEvent.IsoStartFailed("stale")).isEmpty())
    }

    @Test fun storageFullStopsOnlyIsoAndPersistsLiveIntentAccurately() {
        val c = LiveController()
        c.on(LiveEvent.UserStart(intent, 0))

        val effects = c.on(LiveEvent.IsoStorageFull)
        assertEquals(listOf(LiveEffect.IsoFailure("Not enough free space for the ISO", storageFull = true)),
            effects.filterIsInstance<LiveEffect.IsoFailure>())
        assertTrue(c.on(LiveEvent.IsoStorageFull).isEmpty())

        assertTrue(LiveEffect.StopIso in effects) // Idempotent: LiveRig already closed this take.
        assertTrue(LiveEffect.Persist(intent.copy(iso = false, sending = true)) in effects)
        assertTrue(LiveEffect.RecordOutcome(Outcome.ISO_FAILED, "Not enough free space for the ISO") in effects)
        assertFalse(LiveEffect.StopLive in effects || LiveEffect.StopService in effects || LiveEffect.ClearIntent in effects)
        assertEquals(LiveMode.Running(intent, 0, live = true, iso = false), c.mode)

        val isoOnly = LiveController()
        isoOnly.on(LiveEvent.UserStart(intent.copy(sending = false), 0))
        isoOnly.on(LiveEvent.StopLiveConfirmed)
        val ended = isoOnly.on(LiveEvent.IsoStorageFull)
        assertEquals(listOf(LiveEffect.IsoFailure("Not enough free space for the ISO", terminal = true, storageFull = true)),
            ended.filterIsInstance<LiveEffect.IsoFailure>())
        assertTrue(LiveEffect.ReleaseLocks in ended && LiveEffect.StopService in ended)
        assertTrue(LiveEffect.ClearIntent in ended)
        assertEquals(LiveMode.Ended(Outcome.ISO_FAILED), isoOnly.mode)
    }

    /** Lead (#1070): the app never ends a broadcast for battery; only the phone switching off does. A seen shutdown
     *  closes the ISO before the service stops and records the battery outcome; live and the ISO both stop. */
    @Test fun aSeenShutdownClosesTheIsoSafelyAndSaysSoNextTime() {
        val c = LiveController()
        c.on(LiveEvent.UserStart(intent, 0))
        val fx = c.on(LiveEvent.PhoneShutdown(batteryLow = true))
        assertTrue(fx.indexOf(LiveEffect.StopIso) < fx.indexOf(LiveEffect.StopService))
        assertTrue(LiveEffect.RecordOutcome(Outcome.ENDED_BATTERY) in fx)
        assertEquals(LiveMode.Ended(Outcome.ENDED_BATTERY), c.mode)
    }

    @Test fun callTakesTheMicAndGivesItBackUnlessMuted() {
        val c = LiveController()
        c.on(LiveEvent.UserStart(intent, 0))
        assertTrue(c.micSending)
        assertEquals(listOf(LiveEffect.MicLive(false), LiveEffect.Cue(LiveCue.MIC_IN_CALL), LiveEffect.Notify), c.on(LiveEvent.CallStarted))
        assertTrue(c.mode is LiveMode.Running) // camera keeps going
        assertEquals(listOf(LiveEffect.MicLive(true), LiveEffect.Cue(LiveCue.MIC_BACK), LiveEffect.Notify), c.on(LiveEvent.CallEnded))
        assertTrue(c.micSending)
        c.on(LiveEvent.ToggleMute)
        c.on(LiveEvent.CallStarted)
        val after = c.on(LiveEvent.CallEnded)
        assertFalse(after.any { it == LiveEffect.MicLive(true) })
        assertTrue(LiveEffect.Cue(LiveCue.CALL_ENDED_STILL_MUTED) in after)
        assertFalse(c.micSending)
    }

    @Test fun interruptedIsoOnlyDoesNotResumeMediaEvenWithinTheResumeWindow() {
        val stopped = intent.copy(iso = true, sending = false, aliveAtMs = 1_000_000)
        val c = LiveController()
        assertEquals(listOf(LiveEffect.PostInterrupted(isoOnly = true)), c.on(LiveEvent.Restored(stopped, ExitKind.OTHER)))
        val effects = c.on(LiveEvent.ResumeTap(99, 1_000_001))
        assertEquals(LiveMode.Idle, c.mode)
        assertTrue(LiveEffect.ClearIntent in effects)
        assertTrue(LiveEffect.OpenPreview(stopped) in effects)
        assertEquals(LiveIntent("eng", "src", true, true, true, true, 5, aliveAtMs = 1_000_000,
            sending = false, destination = null, sent = false),
            effects.filterIsInstance<LiveEffect.RecordInterrupted>().single().intent)
        assertFalse(effects.any { it is LiveEffect.StartMedia })
    }

    @Test fun liveAndLiveIsoInterruptionsKeepBroadcastResumeSemantics() {
        for (iso in listOf(false, true)) {
            val live = intent.copy(iso = iso, sending = true, aliveAtMs = 1_000_000)
            val c = LiveController()
            assertEquals(listOf(LiveEffect.PostInterrupted(isoOnly = false)), c.on(LiveEvent.Restored(live, ExitKind.OTHER)))
            val resumed = c.on(LiveEvent.ResumeTap(9, 1_000_001))
            assertTrue(resumed.any { it is LiveEffect.StartMedia })
            assertFalse(resumed.any { it is LiveEffect.RecordInterrupted })
        }
    }

    @Test fun interruptionAlertNeverStartsCaptureEvenInsideTheResumeWindow() {
        val c = LiveController()
        c.on(LiveEvent.Restored(intent, ExitKind.OTHER))
        val fx = c.on(LiveEvent.OpenInterruptedPreview)
        assertTrue(LiveEffect.ClearIntent in fx)
        assertTrue(LiveEffect.CancelInterrupted in fx)
        assertFalse(fx.any { it is LiveEffect.StartMedia })
        assertEquals(LiveMode.Idle, c.mode)
        assertTrue(c.on(LiveEvent.OpenInterruptedPreview).isEmpty())
    }

    @Test fun killedProcessResumesOnTapWithinFiveMinutesElseOpensThePreview() {
        val alive = intent.copy(aliveAtMs = 1_000_000)
        val c = LiveController()
        assertEquals(listOf(LiveEffect.PostInterrupted(isoOnly = false)), c.on(LiveEvent.Restored(alive, ExitKind.OTHER)))
        val fx = c.on(LiveEvent.ResumeTap(99, 1_000_000 + 4 * 60_000))
        assertEquals(LiveEffect.CancelInterrupted, fx.first())
        assertTrue(LiveEffect.StartMedia(alive) in fx)
        val late = LiveController()
        late.on(LiveEvent.Restored(alive, ExitKind.OTHER))
        val lfx = late.on(LiveEvent.ResumeTap(99, 1_000_000 + 6 * 60_000))
        assertTrue(LiveEffect.OpenPreview(alive) in lfx)
        assertFalse(lfx.any { it is LiveEffect.StartMedia })
        // Lead: the person is told it ENDED (recorded from the persisted intent), not just shown "Not live".
        assertTrue(LiveEffect.RecordInterrupted(alive) in lfx)
        val note = OutcomeNote.text(OutcomeRecord(Outcome.INTERRUPTED, alive.startedAtMs, alive.aliveAtMs, everSent = true),
            alive.aliveAtMs + 6 * 60_000)
        assertEquals("Broadcast ended 6 min ago · the app was closed · not live now", note)
        // ShellActivity opens the preview itself on the same rule (run 9e82f26c: nothing opened it).
        assertFalse(LiveController.resumeOpensPreview(alive, alive.aliveAtMs + LiveController.RESUME_WINDOW_MS))
        assertTrue(LiveController.resumeOpensPreview(alive, alive.aliveAtMs + LiveController.RESUME_WINDOW_MS + 1))
        assertTrue(LiveController.resumeOpensPreview(alive.copy(sending = false, iso = true), alive.aliveAtMs))
        // Android's own Stop / force-stop is the user's stop.
        val d = LiveController()
        val stopped = d.on(LiveEvent.Restored(intent, ExitKind.USER_REQUESTED))
        assertTrue(LiveEffect.ClearIntent in stopped && LiveEffect.RecordOutcome(Outcome.STOPPED_BY_YOU) in stopped)
        assertFalse(stopped.any { it is LiveEffect.StartMedia || it is LiveEffect.PostInterrupted })
    }

    @Test fun intentRoundTripsWithoutCredentials() {
        val json = intent.toJson()
        assertEquals(intent, LiveIntent.parse(json))
        assertFalse(json.contains("http") || json.contains("ces1") || json.contains("token"))
        assertNull(LiveIntent.parse("{\"v\":2}"))
    }

    /**
     * Lead, run 51890651300: a start that never sent, stopped and then force-stopped, read "You stopped live after
     * under a minute" because the ending recorded at the next app start assumed it had sent.
     */
    @Test fun anEndingAfterADeathKnowsWhetherTheBroadcastSent() {
        val never = intent.copy(sent = false)
        assertEquals(never, LiveIntent.parse(never.toJson()))
        val r = OutcomeRecord.afterDeath(Outcome.STOPPED_BY_YOU, never, never.startedAtMs + 5_000)
        assertEquals("Didn't go live · nothing was sent", OutcomeNote.text(r, never.startedAtMs + 6_000))
        val sent = OutcomeRecord.afterDeath(Outcome.STOPPED_BY_YOU, intent.copy(sent = true), intent.startedAtMs + 5_000)
        assertEquals("You stopped live after under a minute", OutcomeNote.text(sent, intent.startedAtMs + 6_000))
        // An intent written before the field existed keeps the old reading (it was live when it died).
        val old = org.json.JSONObject(never.toJson()).apply { remove("sent") }.toString()
        assertTrue(checkNotNull(LiveIntent.parse(old)).sent)
    }

    @Test fun deviceGovernorDegradesAtOnceAndRecoversSlowly() {
        val g = DeviceGovernor(upHoldMs = 60_000)
        assertEquals(DeviceStep.FULL, g.update(DeviceFacts(1, 80, false), 0))
        assertEquals(DeviceStep.LOWER_RESOLUTION, g.update(DeviceFacts(3, 80, false), 1))
        assertEquals(DeviceStep.AUDIO_ONLY, g.update(DeviceFacts(5, 80, false), 2))
        // Cooler: nothing changes until every cause has been clear for a full minute, then back to FULL.
        assertEquals(DeviceStep.AUDIO_ONLY, g.update(DeviceFacts(0, 80, false), 10))
        assertEquals(DeviceStep.AUDIO_ONLY, g.update(DeviceFacts(0, 80, false), 60_009))
        assertEquals(DeviceStep.FULL, g.update(DeviceFacts(0, 80, false), 60_010))
        // Back to warm within the minute restarts the hold for that level.
        assertEquals(DeviceStep.LOWER_RESOLUTION, g.update(DeviceFacts(3, 80, false), 60_011))
        assertEquals(DeviceStep.LOWER_RESOLUTION, g.update(DeviceFacts(0, 80, false), 90_000))
        assertEquals(DeviceStep.LOWER_RESOLUTION, g.update(DeviceFacts(0, 80, false), 149_999))
        assertEquals(DeviceStep.FULL, g.update(DeviceFacts(0, 80, false), 150_000))
        // Low battery on its own degrades, never below the lowest picture (lead: no sound-only for battery); a charger lifts it.
        assertEquals(DeviceStep.LOWEST_RESOLUTION, DeviceGovernor().update(DeviceFacts(null, 4, false), 0))
        assertEquals(DeviceStep.FULL, DeviceGovernor().update(DeviceFacts(null, 4, true), 0))
    }

    @Test fun readinessSaysWhatIsMissingAndLetsTheUserGoOn() {
        val f = Facts(wantCamera = true, wantMic = true, wantIso = true, camera = true, mic = false, notifications = false,
            batteryExempt = false, dataSaverBlocks = true, backgroundDataOff = null, manufacturer = "Xiaomi",
            batteryPercent = 41, charging = false, freeBytes = 1L shl 30)
        val rows = Readiness.rows(f)
        assertFalse(Readiness.ready(rows))
        assertEquals(setOf(Check.MICROPHONE, Check.NOTIFICATIONS, Check.BATTERY_EXEMPTION, Check.BACKGROUND_DATA),
            rows.filter { it.state == CheckState.MISSING }.map { it.check }.toSet())
        assertEquals(CheckState.ADVICE, rows.single { it.check == Check.MAKER_BATTERY }.state)
        assertEquals(CheckState.ADVICE, rows.single { it.check == Check.STORAGE }.state)
        assertTrue(Readiness.blocksTrack(rows, Check.MICROPHONE))
        val ok = Readiness.rows(f.copy(mic = true, notifications = null, batteryExempt = true, dataSaverBlocks = false,
            manufacturer = "Google", freeBytes = 8L shl 30))
        assertTrue(Readiness.ready(ok))
        assertTrue(Readiness.short(ok, ok.map { it.check }.toSet()).isEmpty())
        // Not charging at 41 % is fine; a warning starts under the threshold. The maker row can be marked done.
        assertEquals(CheckState.OK, ok.single { it.check == Check.BATTERY }.state)
        assertEquals(CheckState.ADVICE, Readiness.rows(f.copy(batteryPercent = 19)).single { it.check == Check.BATTERY }.state)
        assertEquals(CheckState.OK, Readiness.rows(f.copy(makerDone = true)).single { it.check == Check.MAKER_BATTERY }.state)
    }

    /** Lead: every Held state (revoked, operator-ended, taken-over, session loss, sign-in refused) ends only the live
     *  leg's sending; the ISO and the intent continue, and nothing stops. */
    @Test fun heldStatesNeverStopTheIsoOrTheBroadcast() {
        val stops = setOf(LiveEffect.StopLive, LiveEffect.StopIso, LiveEffect.ClearIntent, LiveEffect.ReleaseLocks, LiveEffect.StopService)
        for ((held, signIn) in listOf(true to false, true to true, false to true, false to false)) {
            val c = LiveController()
            c.on(LiveEvent.UserStart(intent, 0))
            repeat(3) {
                val fx = c.on(LiveEvent.SessionNotice(held, signIn))
                assertTrue("$held/$signIn: $fx", fx.none { it in stops || it is LiveEffect.RecordOutcome })
            }
            val r = c.mode as LiveMode.Running
            assertTrue(r.live && r.iso)
        }
    }

    @Test fun signInWhileLostAlertsOnceAndClearsWhenResolved() {
        val c = LiveController()
        c.on(LiveEvent.UserStart(intent, 0))
        assertFalse(c.on(LiveEvent.SessionNotice(held = true, signInWhileLost = false)).any { it is LiveEffect.SignInAlert })
        assertTrue(LiveEffect.SignInAlert(true) in c.on(LiveEvent.SessionNotice(true, true)))
        assertFalse(c.on(LiveEvent.SessionNotice(true, true)).any { it is LiveEffect.SignInAlert })   // once
        assertTrue(LiveEffect.SignInAlert(false) in c.on(LiveEvent.SessionNotice(false, false)))
        // Not live (ISO only, or idle): no alert about sending.
        val iso = LiveController(); iso.on(LiveEvent.UserStart(intent, 0)); iso.on(LiveEvent.StopLiveConfirmed)
        assertTrue(iso.on(LiveEvent.SessionNotice(true, true)).isEmpty())
    }

    @Test fun stoppingLiveClearsSignInAlertEvenWhenIsoContinues() {
        val c = LiveController()
        c.on(LiveEvent.UserStart(intent.copy(iso = true), 0))
        assertTrue(LiveEffect.SignInAlert(true) in c.on(LiveEvent.SessionNotice(true, true)))
        assertTrue(LiveEffect.SignInAlert(false) in c.on(LiveEvent.StopLiveConfirmed))
        assertTrue((c.mode as LiveMode.Running).iso)
        assertTrue(c.on(LiveEvent.SessionNotice(true, true)).isEmpty())
        c.on(LiveEvent.StopIso)
        c.on(LiveEvent.UserStart(intent, 10))
        assertTrue(LiveEffect.SignInAlert(true) in c.on(LiveEvent.SessionNotice(true, true)))
    }
}
