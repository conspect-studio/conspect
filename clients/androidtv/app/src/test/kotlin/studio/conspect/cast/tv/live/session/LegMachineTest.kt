package studio.conspect.cast.tv.live.session

import org.junit.Assert.*
import org.junit.Test

class LegMachineTest {
    private fun machine(vararg t: Transport = arrayOf(Transport.MOQ, Transport.WEBRTC)) = LegMachine(TransportPolicy(t.toList()))
    private val net = LegFailure.Network("quic timeout")

    @Test fun startDialsMoqFirstAndLiveOnlyAfterMedia() {
        val m = machine()
        assertEquals(listOf(LegEffect.Dial(Transport.MOQ, 1)), m.on(LegEvent.Start))
        assertFalse(m.state.sending)
        m.on(LegEvent.Flowing(10))
        assertEquals(LegState.Live(Transport.MOQ, 10), m.state)
        assertTrue(m.state.sending)
        assertEquals(emptyList<LegEffect>(), m.on(LegEvent.Start))
    }

    @Test fun dropWhileLiveReconnectsOnSameTransportAndIsNeverShownLive() {
        val m = machine()
        m.on(LegEvent.Start); m.on(LegEvent.Flowing(0))
        val fx = m.on(LegEvent.Lost(LegFailure.Stalled, 5_000))
        assertEquals(listOf(LegEffect.Teardown, LegEffect.ScheduleRetry(1, 500)), fx)
        assertEquals(LegState.Reconnecting(Transport.MOQ, 1, 5_000), m.state)
        assertFalse(m.state.sending)
        // MoQ worked in this session: a later drop never moves to WebRTC.
        m.on(LegEvent.RetryDue(1))
        m.on(LegEvent.Lost(net, 6_000))
        m.on(LegEvent.RetryDue(2))
        assertEquals(LegState.Connecting(Transport.MOQ, 2), m.state)
    }

    @Test fun moqThatNeverConnectsFallsBackToWebRtc() {
        val m = machine()
        m.on(LegEvent.Start)
        m.on(LegEvent.Lost(net, 0)); m.on(LegEvent.RetryDue(1))
        val fx = m.on(LegEvent.Lost(net, 1))
        assertEquals(LegEffect.ScheduleRetry(1, 0), fx.last())
        m.on(LegEvent.RetryDue(1))
        assertEquals(LegState.Connecting(Transport.WEBRTC, 1), m.state)
        m.on(LegEvent.Flowing(2))
        assertEquals(Transport.WEBRTC, (m.state as LegState.Live).transport)
    }

    @Test fun moqNotOfferedFallsBackAtOnce() {
        val m = machine()
        m.on(LegEvent.Start)
        m.on(LegEvent.Lost(LegFailure.fromHttp(503, "https://conspect.studio/problems/moq-unavailable"), 0))
        m.on(LegEvent.RetryDue(1))
        assertEquals(LegState.Connecting(Transport.WEBRTC, 1), m.state)
    }

    @Test fun sessionCodecAndPersonFailuresNeverFallBackAndHoldForTheSupervisor() {
        for ((f, kind) in listOf(LegFailure.fromHttp(401) to HoldKind.SESSION,
            LegFailure.fromHttp(410, "https://conspect.studio/problems/operator-ended") to HoldKind.PERSON,
            LegFailure.fromHttp(403, "https://conspect.studio/problems/role-changed") to HoldKind.PERSON,
            LegFailure.fromHttp(410) to HoldKind.SESSION,
            LegFailure.fromHttp(422, "https://conspect.studio/problems/unsupported-codec") to HoldKind.ENCODING,
            LegFailure.Codec("avc1.640033 not decodable") to HoldKind.ENCODING,
            LegFailure.PersonNeeded(PersonReason.TAKEN_OVER) to HoldKind.PERSON)) {
            val m = machine()
            m.on(LegEvent.Start)
            assertEquals(listOf(LegEffect.Teardown), m.on(LegEvent.Lost(f, 0)))
            assertEquals(LegState.Held(f, kind, 0), m.state)
            assertFalse(m.state.sending); assertFalse(m.state.terminal)
            // Neither a timer nor a network change redials a held leg; the supervisor's Resume does, on MoQ again.
            assertEquals(emptyList<LegEffect>(), m.on(LegEvent.RetryDue(1)))
            assertEquals(emptyList<LegEffect>(), m.on(LegEvent.NetworkChanged(1)))
            assertEquals(listOf(LegEffect.Dial(Transport.MOQ, 1)), m.on(LegEvent.Resume))
            assertEquals(LegState.Connecting(Transport.MOQ, 1), m.state)
        }
    }

    @Test fun busyAndProxyRefusalsRetryAndNeverFallBack() {
        for (f in listOf(LegFailure.fromHttp(409), LegFailure.fromHttp(503, "https://conspect.studio/problems/moq-capacity"),
            LegFailure.fromHttp(429), LegFailure.fromHttp(500), LegFailure.fromHttp(403), LegFailure.fromHttp(422))) {
            val m = machine(Transport.MOQ)
            m.on(LegEvent.Start); m.on(LegEvent.Flowing(0))
            assertTrue("$f", m.on(LegEvent.Lost(f, 1)).last() is LegEffect.ScheduleRetry)
            assertTrue(m.state is LegState.Reconnecting)
        }
    }

    @Test fun unavailableWithoutAlternativeKeepsRetrying() {
        val m = machine(Transport.MOQ)
        m.on(LegEvent.Start)
        val fx = m.on(LegEvent.Lost(LegFailure.fromHttp(404), 0))
        assertEquals(LegEffect.ScheduleRetry(1, 500), fx.last())
        assertTrue(m.state is LegState.Reconnecting)
    }

    @Test fun retriesNeverEndAndBackoffIsCapped() {
        // Owner decision (#1070): only the user's stop ends a broadcast, so a network outage never becomes an end.
        val m = machine(Transport.MOQ)
        m.on(LegEvent.Start)
        val delays = ArrayList<Long>()
        for (a in 1..1_000) {
            val fx = m.on(LegEvent.Lost(net, a.toLong()))
            delays += (fx.last() as LegEffect.ScheduleRetry).delayMs
            assertEquals(LegEffect.Dial(Transport.MOQ, a), m.on(LegEvent.RetryDue(a)).single())
        }
        assertEquals(listOf(500L, 1_000L, 2_000L, 4_000L, 8_000L, 8_000L), delays.take(6))
        assertTrue(delays.all { it <= 8_000L })
        assertEquals(LegState.Connecting(Transport.MOQ, 1_000), m.state)
        // A success resets the backoff.
        m.on(LegEvent.Flowing(5))
        assertEquals(500L, (m.on(LegEvent.Lost(net, 6)).last() as LegEffect.ScheduleRetry).delayMs)
    }

    @Test fun networkChangeRedialsAtOnceAndMakesTheOldTimerStale() {
        val m = machine(Transport.MOQ)
        m.on(LegEvent.Start); m.on(LegEvent.Flowing(0))
        repeat(4) { i -> m.on(LegEvent.Lost(net, i.toLong())); m.on(LegEvent.RetryDue(i + 1)) }
        m.on(LegEvent.Lost(net, 10))
        val waiting = m.state as LegState.Reconnecting
        assertEquals(listOf(LegEffect.Dial(Transport.MOQ, waiting.attempt + 1)), m.on(LegEvent.NetworkChanged(11)))
        assertEquals(emptyList<LegEffect>(), m.on(LegEvent.RetryDue(waiting.attempt)))
        assertEquals(emptyList<LegEffect>(), m.on(LegEvent.NetworkChanged(12))) // only while waiting
    }

    @Test fun staleRetryTimerIsIgnored() {
        val m = machine(Transport.MOQ)
        m.on(LegEvent.Start)
        m.on(LegEvent.Lost(net, 0))
        assertEquals(emptyList<LegEffect>(), m.on(LegEvent.RetryDue(7)))
        assertTrue(m.state is LegState.Reconnecting)
    }

    @Test fun stopIsFinalFromEveryState() {
        val starts = listOf<(LegMachine) -> Unit>(
            {}, { it.on(LegEvent.Start) }, { it.on(LegEvent.Start); it.on(LegEvent.Flowing(0)) },
            { it.on(LegEvent.Start); it.on(LegEvent.Lost(net, 0)) },
            { it.on(LegEvent.Start); it.on(LegEvent.Lost(LegFailure.fromHttp(401), 0)) },
            { it.on(LegEvent.Start); it.on(LegEvent.Lost(LegFailure.PersonNeeded(PersonReason.TAKEN_OVER), 0)) })
        for (prep in starts) {
            val m = machine()
            prep(m)
            assertEquals(listOf(LegEffect.Teardown), m.on(LegEvent.Stop))
            assertEquals(LegState.Stopped, m.state)
            for (e in listOf(LegEvent.Start, LegEvent.Flowing(1), LegEvent.RetryDue(1), LegEvent.Lost(net, 1),
                LegEvent.Resume, LegEvent.NetworkChanged(1))) {
                assertEquals(emptyList<LegEffect>(), m.on(e))
            }
            assertEquals(LegState.Stopped, m.state)
        }
    }

    /** Lead (#1070): renewal from half the life, retries with backoff, the old leg kept until 1 s before the deadline. */
    @Test fun leaseTimerRenewsFromHalfTheLifeAndKeepsTheOldLegToTheEnd() {
        val t = LeaseTimer(requestStartedMs = 1_000, expiresInMs = 60_000)
        assertEquals(31_000L, t.renewAtMs)
        assertEquals(60_000L, t.stopAtMs)
        assertEquals(listOf(1_000L, 2_000L, 4_000L, 4_000L), (1..4).map(t::backoffMs))
        // ~29 s of renewal window: room for many attempts on a slow network.
        assertTrue(t.canRenew(58_500)); assertFalse(t.canRenew(58_501))
    }

    @Test fun leaseTimerFollowsTheWebPlayer() {
        val t = LeaseTimer(requestStartedMs = 1_000, expiresInMs = 60_000)
        assertEquals(61_000L, t.deadlineMs)
        assertEquals(53_000L, t.renewAtMs)
        assertEquals(56_000L, t.stopAtMs)
        assertTrue(t.canRenew(54_500)); assertFalse(t.canRenew(54_501))
        assertEquals(54_500L, t.retryRenewAt(53_500)); assertNull(t.retryRenewAt(54_000))
        val short = LeaseTimer(0, 10_000)
        assertEquals(6_000L, short.renewAtMs)
        assertEquals(9_000L, short.stopAtMs)
        assertThrows(IllegalArgumentException::class.java) { LeaseTimer(0, 0) }
        assertThrows(IllegalArgumentException::class.java) { LeaseTimer(0, 3_000_000_000L) }
    }

    @Test fun draft3FetchesANewGrantOnlyForSomethingNewAnUnknownTokenOrAnEndedSession() {
        // A running session is never re-granted early: for the same object that would be a takeover.
        assertNull(GrantRule.needsNewGrant(startingSomethingNew = false, unknownToken = false, sessionEnded = false))
        assertEquals(GrantRule.Why.NEW_OBJECT_OR_OPERATION, GrantRule.needsNewGrant(true, false, false))
        assertEquals(GrantRule.Why.UNKNOWN_TOKEN, GrantRule.needsNewGrant(false, true, false))
        assertEquals(GrantRule.Why.SESSION_ENDED, GrantRule.needsNewGrant(false, false, true))
        for (r in PersonReason.entries) {
            assertEquals(LegFailure.PersonNeeded(r), LegFailure.fromHttp(410, "https://conspect.studio/problems/${r.code}"))
        }
        assertEquals(9, PersonReason.entries.size)
        // role-changed stops only as a refusal: fromHttp is called for non-2xx answers only, so a promotion never is.
        assertEquals(LegFailure.PersonNeeded(PersonReason.ROLE_CHANGED), LegFailure.fromHttp(403, "https://conspect.studio/problems/role-changed"))
        assertNull(LegFailure.fromHttp(503, "https://conspect.studio/problems/account-grants-unavailable").hold)
        assertNull(LegFailure.fromHttp(409, "https://conspect.studio/problems/engine-offline").hold)
    }

    @Test fun rejectedOrExpiredTicketRedialsWithAFreshLeaseNotAHold() {
        for (f in listOf(LegFailure.TicketRejected(401), LegFailure.TicketRejected(403), LegFailure.TicketRejected(408))) {
            val m = machine(Transport.MOQ)
            m.on(LegEvent.Start); m.on(LegEvent.Flowing(0))
            assertEquals(listOf(LegEffect.Teardown, LegEffect.ScheduleRetry(1, 500)), m.on(LegEvent.Lost(f, 1)))
            assertEquals(listOf(LegEffect.Dial(Transport.MOQ, 1)), m.on(LegEvent.RetryDue(1)))
        }
    }
}
