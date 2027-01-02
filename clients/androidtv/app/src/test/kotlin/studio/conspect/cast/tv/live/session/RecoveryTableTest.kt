package studio.conspect.cast.tv.live.session

import org.junit.Assert.*
import org.junit.Test

/**
 * Owner decision (#1070): with the user's intent live, every failure class returns to sending without a tap once the
 * fault clears, except the named human decisions. A simulated clock drives two real [LegMachine]s (publish, return)
 * and a real [LiveSupervisor]; a dial succeeds unless the injected fault says otherwise.
 */
class RecoveryTableTest {
    @Test fun mediaFlowEpochGateArmsRedialButNotSeamlessRenewal() {
        val gate = studio.conspect.cast.tv.live.media.MediaFlowEpochGate()
        gate.begin(1)
        assertTrue(gate.report(1))
        assertFalse("seamless renewal stays in the same media epoch", gate.report(1))
        gate.begin(2)
        assertFalse("callbacks from retired decoders are stale", gate.report(1))
        assertTrue("active redial rearms first media", gate.report(2))
        assertFalse(gate.report(2))
    }

    @Test fun returnStateGateRejectsOldAndDuplicateSnapshots() {
        val gate = studio.conspect.cast.tv.live.service.ReturnStateGate()
        val connecting = LegState.Connecting(Transport.MOQ, 1)
        gate.begin(1)
        assertTrue(gate.accept(1, connecting))
        assertFalse(gate.accept(1, connecting))
        gate.begin(2)
        assertFalse(gate.accept(1, LegState.Held(LegFailure.Network("retired"), HoldKind.ENCODING, 2)))
        assertTrue(gate.accept(2, connecting))
    }

    private class World(val faultUntilMs: Long, val fault: (LegId, Encoding?) -> LegFailure?,
        val renew: (Long) -> RenewOutcome = { RenewOutcome.OK }) {
        var now = 0L
        val legs = mapOf(LegId.PUBLISH to LegMachine(TransportPolicy(listOf(Transport.MOQ, Transport.WEBRTC))),
            LegId.RETURN to LegMachine(TransportPolicy(listOf(Transport.MOQ))))
        val sup = LiveSupervisor(LiveSupervisor.ladder(VideoStep(1920, 1080, 30)), wantAudio = true)
        private val timers = ArrayList<Pair<Long, () -> Unit>>()
        val publishLiveAt = ArrayList<Long>()
        var publishDisturbedByReturn = false
        var reconfigures = 0

        fun leg(id: LegId, e: LegEvent) {
            val m = legs.getValue(id)
            for (fx in m.on(e)) when (fx) {
                is LegEffect.Dial -> at(now + 50) { dialled(id) }
                is LegEffect.ScheduleRetry -> at(now + fx.delayMs) { leg(id, LegEvent.RetryDue(fx.attempt)) }
                LegEffect.Teardown -> {}
            }
            val s = m.state
            if (s is LegState.Held && e is LegEvent.Lost) sup(SupEvent.LegHeld(id, s.failure, s.kind, now))
            if (s is LegState.Live && e is LegEvent.Flowing) {
                sup(SupEvent.LegLive(id, now)); if (id == LegId.PUBLISH) publishLiveAt += now
            }
        }

        private fun dialled(id: LegId) {
            val f = if (now < faultUntilMs) fault(id, if (id == LegId.PUBLISH) sup.encoding else null) else null
            if (f == null) leg(id, LegEvent.Flowing(now)) else leg(id, LegEvent.Lost(f, now))
        }

        fun sup(e: SupEvent) {
            for (fx in sup.on(e)) when (fx) {
                SupEffect.RenewSession -> at(now + 200) { sup(SupEvent.Renewed(renew(now), now)) }
                is SupEffect.Resume -> leg(fx.leg, LegEvent.Resume)
                is SupEffect.Reconfigure -> { reconfigures++; leg(LegId.PUBLISH, LegEvent.Resume) }
                is SupEffect.ScheduleTick -> at(fx.atMs) { sup(SupEvent.Tick(now)) }
            }
        }

        fun at(t: Long, f: () -> Unit) { timers += t to f }

        fun run(untilMs: Long) {
            while (true) {
                val next = timers.minByOrNull { it.first } ?: break
                if (next.first > untilMs) break
                timers.remove(next)
                now = maxOf(now, next.first)
                next.second()
            }
            now = untilMs
        }

        fun start() { leg(LegId.PUBLISH, LegEvent.Start); leg(LegId.RETURN, LegEvent.Start) }
    }

    private val transient = mapOf(
        "network" to LegFailure.Network("quic timeout"),
        "stalled" to LegFailure.Stalled,
        "ticket rejected" to LegFailure.TicketRejected(401),
        "lease expired" to LegFailure.TicketRejected(408),
        "busy 409 (own half-open session)" to LegFailure.fromHttp(409),
        "capacity 503" to LegFailure.fromHttp(503, "https://conspect.studio/problems/moq-capacity"),
        "rate limited 429" to LegFailure.fromHttp(429, null, 30_000),
        "server 500" to LegFailure.fromHttp(500),
        "proxy 403" to LegFailure.fromHttp(403),
        "proxy 422" to LegFailure.fromHttp(422),
        "session 401" to LegFailure.fromHttp(401),
        "unnamed 403 (engine)" to LegFailure.fromHttp(403, "https://conspect.studio/problems/forbidden"),
        "grants unavailable" to LegFailure.fromHttp(503, "https://conspect.studio/problems/account-grants-unavailable"),
        "engine offline" to LegFailure.fromHttp(409, "https://conspect.studio/problems/engine-offline"),
        "session ended 410" to LegFailure.fromHttp(410),
        "moq unavailable" to LegFailure.fromHttp(503, "https://conspect.studio/problems/moq-unavailable"),
        "unknown end reason" to LegFailure.fromHttp(403, "https://conspect.studio/problems/something-new"),
    )

    @Test fun everyTransientClassRecoversWithoutATap() {
        for ((name, f) in transient) {
            val w = World(faultUntilMs = 10 * 60_000L, fault = { _, _ -> f })
            w.start()
            w.run(10 * 60_000L + 6 * 60_000L)
            for (id in LegId.entries) {
                assertTrue("$name: $id not live after the fault cleared: ${w.legs.getValue(id).state}",
                    w.legs.getValue(id).state is LegState.Live)
            }
            assertTrue("$name: notices left ${w.sup.notices}", w.sup.notices.none { it is Notice.Person || it is Notice.SignInNeeded })
        }
    }

    @Test fun returnHeldRecoveryResumesReturnWithoutDisturbingPublish() {
        val sup = LiveSupervisor(LiveSupervisor.ladder(VideoStep(1280, 720, 30)), wantAudio = true,
            heldRetryMs = 100)
        val held = LegFailure.Codec("decoder refused")
        assertEquals(listOf(SupEffect.ScheduleTick(100)), sup.on(SupEvent.LegHeld(LegId.RETURN, held, HoldKind.ENCODING, 0)))
        assertTrue(sup.on(SupEvent.Tick(100)).contains(SupEffect.Resume(LegId.RETURN)))
        assertEquals(emptyList<SupEffect>(), sup.on(SupEvent.LegLive(LegId.RETURN, 110)))
        assertEquals(Encoding(VideoStep(1280, 720, 30), true), sup.encoding)
    }

    @Test fun returnRetryEffectDoesNotChangePublishEncoding() {
        val sup = LiveSupervisor(LiveSupervisor.ladder(VideoStep(1280, 720, 30)), wantAudio = true,
            heldRetryMs = 100)
        sup.on(SupEvent.LegHeld(LegId.RETURN, LegFailure.Codec("decoder refused"), HoldKind.ENCODING, 0))
        // The supervisor only emits a return resume; disabling the leg is enforced by LiveRig's active-instance guard.
        assertTrue(sup.on(SupEvent.Tick(100)).contains(SupEffect.Resume(LegId.RETURN)))
        assertEquals(Encoding(VideoStep(1280, 720, 30), true), sup.encoding)
    }

    @Test fun codecRefusalStepsDownThenAudioOnlyAndClimbsBackToVideo() {
        // The engine refuses video above 480p30 for the first 10 minutes, then accepts video again.
        val w = World(faultUntilMs = Long.MAX_VALUE, fault = { id, enc ->
            if (id == LegId.PUBLISH && enc?.video != null && (enc.video.height > 480 || w0 < 600_000)) LegFailure.Codec("refused") else null
        })
        w.start()
        w.run(60_000)
        assertTrue(w.legs.getValue(LegId.PUBLISH).state is LegState.Live)
        assertNull("audio only while video is refused", w.sup.encoding.video)
        assertTrue(Notice.AudioOnly in w.sup.notices)
        w0 = 600_000
        w.run(30 * 60_000L)
        // Video comes back at the ladder's lowest rung, now 320x180 at the full rate (#1156: smaller, never slower).
        assertEquals(VideoStep(320, 180, 30), w.sup.encoding.video)
        assertTrue(w.legs.getValue(LegId.PUBLISH).state is LegState.Live)
        assertTrue(w.reconfigures >= 4)
    }
    private var w0 = 0L

    @Test fun nothingWorksStillRetriesPeriodically() {
        var refuse = true
        val w = World(faultUntilMs = Long.MAX_VALUE, fault = { id, _ -> if (id == LegId.PUBLISH && refuse) LegFailure.Codec("x") else null })
        w.start()
        w.run(5 * 60_000L)
        assertTrue(w.legs.getValue(LegId.PUBLISH).state is LegState.Held)
        refuse = false
        w.run(10 * 60_000L)
        assertTrue(w.legs.getValue(LegId.PUBLISH).state is LegState.Live)
        assertEquals(1920, w.sup.encoding.video?.width) // the whole ladder again, best first
    }

    @Test fun refusedRefreshTokenAsksTheUserAndKeepsRetryingTheEngine() {
        var signedIn = false
        val w = World(faultUntilMs = Long.MAX_VALUE, fault = { _, _ -> if (!signedIn) LegFailure.fromHttp(401) else null },
            renew = { if (signedIn) RenewOutcome.OK else RenewOutcome.REFRESH_REFUSED })
        w.start()
        w.run(3 * 60_000L)
        assertTrue(Notice.SignInNeeded in w.sup.notices)
        assertTrue(w.legs.values.all { it.state is LegState.Held || it.state is LegState.Connecting })
        signedIn = true
        w.sup(SupEvent.SignedIn(w.now))
        w.run(5 * 60_000L)
        assertTrue(w.legs.values.all { it.state is LegState.Live })
        assertFalse(Notice.SignInNeeded in w.sup.notices)
    }

    @Test fun refusedRefreshWhileTheEngineSessionIsHealthyNeverTouchesMedia() {
        val w = World(faultUntilMs = 0, fault = { _, _ -> null })
        w.start()
        w.run(10_000)
        val before = w.legs.mapValues { it.value.state }
        assertTrue(before.values.all { it is LegState.Live })
        w.sup(SupEvent.RefreshRefused(w.now))
        assertTrue(Notice.SignInNeeded in w.sup.notices)
        w.run(60 * 60_000L)
        // Not one state change on either leg: no teardown, no redial, no pause.
        assertEquals(before, w.legs.mapValues { it.value.state })
        assertEquals(listOf(50L), w.publishLiveAt)
        assertEquals(0, w.reconfigures)
        w.sup(SupEvent.SignedIn(w.now))
        assertFalse(Notice.SignInNeeded in w.sup.notices)
        assertEquals(before, w.legs.mapValues { it.value.state })
    }

    @Test fun backendUnreachableRetriesRenewalForEver() {
        val w = World(faultUntilMs = 20 * 60_000L, fault = { _, _ -> LegFailure.SessionEnded },
            renew = { now -> if (now < 20 * 60_000L) RenewOutcome.BACKEND_UNREACHABLE else RenewOutcome.OK })
        w.start()
        w.run(25 * 60_000L)
        assertTrue(w.legs.values.all { it.state is LegState.Live })
    }

    @Test fun onlyNamedHumanDecisionsWaitForAPerson() {
        for (r in PersonReason.entries) {
            val w = World(faultUntilMs = 60_000, fault = { id, _ -> if (id == LegId.PUBLISH) LegFailure.PersonNeeded(r) else null })
            w.start()
            w.run(10 * 60_000L)
            assertTrue("$r must wait", w.legs.getValue(LegId.PUBLISH).state is LegState.Held)
            assertTrue(Notice.Person(LegId.PUBLISH, r) in w.sup.notices)
            assertTrue("return unaffected", w.legs.getValue(LegId.RETURN).state is LegState.Live)
            w.sup(SupEvent.PersonDecided(LegId.PUBLISH, w.now))
            w.run(11 * 60_000L)
            assertTrue(w.legs.getValue(LegId.PUBLISH).state is LegState.Live)
        }
        assertEquals(LegFailure.PersonNeeded(PersonReason.TAKEN_OVER), LegFailure.fromHttp(409, "https://conspect.studio/problems/taken-over"))
    }

    /** Lead (engine contract): offline for over an hour, the engine ended the session; on return, a new grant and
     *  live again with no tap. Network failures for 70 min, then every dial is 410 session-ended until renewed. */
    @Test fun anHourOfflineThenSessionEndedRenewsAndGoesLiveWithoutATap() {
        var renewed = false
        val w = World(faultUntilMs = Long.MAX_VALUE, fault = { _, _ ->
            when {
                w1 < 70 * 60_000L -> LegFailure.Network("no route")
                !renewed -> LegFailure.fromHttp(410, "https://conspect.studio/problems/session-ended")
                else -> null
            }
        }, renew = { renewed = true; RenewOutcome.OK })
        w.start()
        while (w.now < 70 * 60_000L) { w.run(w.now + 60_000); w1 = w.now }
        assertFalse(renewed)
        w.run(w.now + 2 * 60_000L); w1 = w.now
        assertTrue("renewed by itself", renewed)
        assertTrue(w.legs.values.all { it.state is LegState.Live })
        assertTrue(w.sup.notices.none { it is Notice.Person })
    }
    private var w1 = 0L

    /** An engine restarted with an empty session store answers 401 on its own endpoint: a new grant, no tap. */
    @Test fun engineRestartWith401RenewsWithoutATap() {
        var renewed = false
        val w = World(faultUntilMs = Long.MAX_VALUE, fault = { _, _ -> if (!renewed) LegFailure.fromHttp(401, "https://conspect.studio/problems/unauthorized") else null },
            renew = { renewed = true; RenewOutcome.OK })
        w.start()
        w.run(60_000)
        assertTrue(renewed)
        assertTrue(w.legs.values.all { it.state is LegState.Live })
    }

    /** 503 with Retry-After: waits at least that long, never gives up, live once the engine is back. */
    @Test fun unavailableWithRetryAfterRetriesForEver() {
        val f = LegFailure.fromHttp(503, null, TransportPolicy.retryAfterMs("120"))
        assertTrue(f is LegFailure.Busy && f.hold == null)
        val w = World(faultUntilMs = 3 * 60 * 60_000L, fault = { _, _ -> f })
        w.start()
        w.run(3 * 60 * 60_000L - 1)
        assertTrue(w.legs.values.none { it.state is LegState.Held || it.state is LegState.Stopped })
        w.run(3 * 60 * 60_000L + 5 * 60_000L)
        assertTrue(w.legs.values.all { it.state is LegState.Live })
    }

    /** user-stopped, revoked, operator-ended, taken-over: held for a person, never renewed or redialled by themselves. */
    @Test fun humanEndsNeverAutoResume() {
        for (slug in listOf("user-stopped", "revoked", "operator-ended", "taken-over")) {
            val f = LegFailure.fromHttp(410, "https://conspect.studio/problems/$slug")
            assertTrue(slug, f is LegFailure.PersonNeeded)
            var renews = 0
            val w = World(faultUntilMs = 60_000, fault = { id, _ -> if (id == LegId.PUBLISH) f else null },
                renew = { renews++; RenewOutcome.OK })
            w.start()
            w.run(3 * 60 * 60_000L)
            assertTrue("$slug must wait for a person", w.legs.getValue(LegId.PUBLISH).state is LegState.Held)
            assertEquals("$slug renewed a session", 0, renews)
        }
    }

    /** The supervisor has no way to touch the local ISO or end the broadcast: its effects are renew, reconfigure the
     *  publish encoding, resume a leg, schedule a tick. Exhaustive `when` below fails to compile if one is added. */
    @Test fun noSupervisorEffectCanStopTheIsoOrTheBroadcast() {
        fun allowed(fx: SupEffect): Boolean = when (fx) {
            SupEffect.RenewSession, is SupEffect.Reconfigure, is SupEffect.Resume, is SupEffect.ScheduleTick -> true
        }
        val sup = LiveSupervisor(LiveSupervisor.ladder(VideoStep(1280, 720, 30)), wantAudio = true)
        val failures = PersonReason.entries.map { LegFailure.PersonNeeded(it) } + LegFailure.SessionEnded +
            LegFailure.SessionAuth(401) + LegFailure.Codec("x")
        var t = 0L
        for (f in failures) for (leg in LegId.entries) {
            t += 1_000
            sup.on(SupEvent.LegHeld(leg, f, checkNotNull(f.hold), t)).forEach { assertTrue(allowed(it)) }
            sup.on(SupEvent.Renewed(RenewOutcome.REFRESH_REFUSED, t)).forEach { assertTrue(allowed(it)) }
            sup.on(SupEvent.Tick(t + 3_600_000)).forEach { assertTrue(allowed(it)) }
        }
    }

    @Test fun aFailingReturnNeverDisturbsPublishing() {
        for (f in transient.values + LegFailure.Codec("decoder")) {
            val w = World(faultUntilMs = Long.MAX_VALUE, fault = { id, _ -> if (id == LegId.RETURN) f else null })
            w.start()
            w.run(60_000)
            assertEquals("publish went live exactly once with $f", listOf(50L), w.publishLiveAt)
            assertEquals(0, w.reconfigures)
            assertTrue(w.legs.getValue(LegId.PUBLISH).state is LegState.Live)
        }
    }

    @Test fun udpBlockedAfterMoqWorkedReachesWebRtcAndReturnsToMoq() {
        val p = TransportPolicy(listOf(Transport.MOQ, Transport.WEBRTC))
        val m = LegMachine(p)
        m.on(LegEvent.Start); m.on(LegEvent.Flowing(0))
        // Moves to a network that blocks UDP.
        m.on(LegEvent.Lost(LegFailure.Network("quic timeout"), 1_000))
        m.on(LegEvent.NetworkChanged(1_100))
        assertEquals(LegState.Connecting(Transport.MOQ, 2), m.state)
        m.on(LegEvent.Lost(LegFailure.Network("quic timeout"), 1_200))
        val fx = m.on(LegEvent.RetryDue((m.state as LegState.Reconnecting).attempt))
        m.on(LegEvent.Lost(LegFailure.Network("quic timeout"), 1_300))
        assertEquals(Transport.WEBRTC, (m.state as LegState.Reconnecting).transport)
        m.on(LegEvent.RetryDue((m.state as LegState.Reconnecting).attempt)); m.on(LegEvent.Flowing(1_400))
        assertEquals(Transport.WEBRTC, (m.state as LegState.Live).transport)
        // Back on a network with UDP: a change tries MoQ first again.
        m.on(LegEvent.Lost(LegFailure.Network("ice"), 2_000))
        assertEquals(Transport.MOQ, (m.state as LegState.Reconnecting).transport)
        assertTrue(fx.isNotEmpty())
    }

    @Test fun moqThatWorkedOnceIsForgottenAfterALongOutage() {
        val m = LegMachine(TransportPolicy(listOf(Transport.MOQ, Transport.WEBRTC)))
        m.on(LegEvent.Start); m.on(LegEvent.Flowing(0))
        var t = 1_000L
        repeat(40) {
            m.on(LegEvent.Lost(LegFailure.Network("x"), t)); t += 1_000
            val s = m.state as LegState.Reconnecting
            if (s.transport == Transport.WEBRTC) return
            m.on(LegEvent.RetryDue(s.attempt))
        }
        fail("never fell back after ${t} ms without media")
    }

    @Test fun retryAfterIsHonouredAndClamped() {
        val p = TransportPolicy(listOf(Transport.MOQ))
        assertEquals(30_000L, (p.failed(LegFailure.fromHttp(429, null, 30_000)) as Next.Retry).delayMs)
        assertEquals(TransportPolicy.MAX_RETRY_AFTER_MS, (p.failed(LegFailure.Busy(503, 86_400_000)) as Next.Retry).delayMs)
        assertEquals(120_000L, TransportPolicy.retryAfterMs(" 120 "))
        assertNull(TransportPolicy.retryAfterMs("Wed, 21 Oct 2026 07:28:00 GMT"))
        assertNull(TransportPolicy.retryAfterMs("-5"))
    }

    @Test fun proxyRefusalIsConfirmedOnlyAfterRepeatsOverAMinute() {
        val m = LegMachine(TransportPolicy(listOf(Transport.MOQ)))
        m.on(LegEvent.Start)
        var t = 0L
        repeat(10) { m.on(LegEvent.Lost(LegFailure.fromHttp(403), t)); m.on(LegEvent.RetryDue((m.state as LegState.Reconnecting).attempt)); t += 1_000 }
        assertFalse("10 refusals in 10 s are not confirmation", m.refusalConfirmed)
        repeat(4) { m.on(LegEvent.Lost(LegFailure.fromHttp(403), t)); m.on(LegEvent.RetryDue((m.state as LegState.Reconnecting).attempt)); t += 30_000 }
        assertTrue(m.refusalConfirmed)
        assertTrue(m.state is LegState.Connecting) // still retrying
        m.on(LegEvent.Flowing(t))
        assertFalse(m.refusalConfirmed)
    }

    @Test fun ladderKeepsOrientationAndNeverGrows() {
        assertEquals(listOf(VideoStep(1920, 1080, 30), VideoStep(1280, 720, 30), VideoStep(854, 480, 30), VideoStep(320, 180, 30)),
            LiveSupervisor.ladder(VideoStep(1920, 1080, 30)))
        assertEquals(listOf(VideoStep(720, 1280, 30), VideoStep(480, 854, 30), VideoStep(180, 320, 30)),
            LiveSupervisor.ladder(VideoStep(720, 1280, 30)))
    }
}
