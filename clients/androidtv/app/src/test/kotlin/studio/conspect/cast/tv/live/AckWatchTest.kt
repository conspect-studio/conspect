package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.moq.AckWatch
import studio.conspect.cast.tv.live.moq.StallPolicy
import studio.conspect.cast.tv.live.moq.StallPolicy.Action
import studio.conspect.cast.tv.live.moq.AckWatch.Verdict.DEAD
import studio.conspect.cast.tv.live.moq.AckWatch.Verdict.OK
import studio.conspect.cast.tv.live.moq.AckWatch.Verdict.SILENT

/** Lead (#1070): a dead path with the network still "up" must end "Sending" within about 2 s. */
class AckWatchTest {
    @Test fun aPeerThatAcknowledgesIsAlive() {
        val w = AckWatch()
        var t = 0L
        for (i in 0..40) { assertEquals(OK, w.sample(10L * i, 5L * i, t)); t += 250 }
    }

    @Test fun sendingIntoSilenceIsDeadWithin1250msOfTheLastReplyAndUnconfirmedAfter300ms() {
        val w = AckWatch()
        assertEquals(OK, w.sample(100, 50, 0))        // last heard here
        assertEquals(OK, w.sample(110, 50, 250))      // 250 ms silent
        assertEquals(SILENT, w.sample(120, 50, 750))  // 750 ms silent
        assertEquals(SILENT, w.sample(130, 50, 1_000))
        assertEquals(DEAD, w.sample(140, 50, 1_250))  // 1.25 s since the peer was last heard: down well within 2 s
    }

    @Test fun nothingSentIsNeverSilenceAndAnyReplyResets() {
        val w = AckWatch()
        w.sample(100, 50, 0)
        assertEquals(OK, w.sample(100, 50, 5_000))
        w.sample(110, 50, 5_250)
        assertEquals(SILENT, w.sample(120, 50, 6_000))
        assertEquals(OK, w.sample(130, 51, 6_250))
        assertEquals(OK, w.sample(140, 51, 6_500))
        assertEquals(SILENT, w.sample(150, 51, 7_000))
    }

    /** Run 51862616491 (path-dead-5 left Sending after 2136 ms): with the congestion window full of unacknowledged
     *  packets the sender stops sending; that is still silence owed a reply, not a quiet sender. */
    @Test fun aSenderBlockedByUnackedPacketsIsStillSilent() {
        val w = AckWatch()
        assertEquals(OK, w.sample(100, 50, 0))       // last heard
        assertEquals(OK, w.sample(120, 50, 250))
        assertEquals(SILENT, w.sample(130, 50, 500)) // window full from here: no new packets
        assertEquals(SILENT, w.sample(130, 50, 750))
        assertEquals(SILENT, w.sample(130, 50, 1_000))
        assertEquals(DEAD, w.sample(131, 50, 1_250)) // a probe; still 1.25 s from the last reply
        assertEquals(DEAD, w.sample(131, 50, 1_500))
    }

    @Test fun missingCountersNeverDeclareDeath() {
        val w = AckWatch()
        assertEquals(OK, w.sample(null, null, 0))
        assertEquals(OK, w.sample(null, 5, 10_000))
    }

    /** Lead: a 2 s handover stall must not cost the connection. Walks a silent path for [silentMs], then acks return. */
    private fun walk(silentMs: Long): List<Action> {
        val w = AckWatch(); var silent = false; var stalled = false; val out = ArrayList<Action>()
        var t = 0L; var sent = 100L; var recv = 50L
        w.sample(sent, recv, t)
        while (t < silentMs + 1_000) {
            t += 250; sent += 10
            if (t > silentMs) recv += 5
            val a = StallPolicy.on(w.sample(sent, recv, t), silent, stalled)
            when (a) {
                Action.HOLD_UNCONFIRMED -> silent = true
                Action.STALL -> stalled = true
                Action.RECOVER, Action.CONFIRM -> { silent = false; stalled = false }
                Action.NONE -> {}
            }
            out += a
        }
        return out
    }

    @Test fun aShortSilenceOnlyHoldsUnitsUnconfirmedAndNeverStalls() {
        val a = walk(1_000)
        assertEquals(listOf(Action.HOLD_UNCONFIRMED, Action.CONFIRM), a.filter { it != Action.NONE })
    }

    @Test fun aTwoSecondStallShowsStalledOnceThenRecoversOnTheSameConnection() {
        val a = walk(2_000).filter { it != Action.NONE }
        assertEquals(listOf(Action.HOLD_UNCONFIRMED, Action.STALL, Action.RECOVER), a)
    }

    @Test fun aLongStallStaysStalledWithoutRepeatingTheStall() {
        val a = walk(20_000).filter { it != Action.NONE }
        assertEquals(listOf(Action.HOLD_UNCONFIRMED, Action.STALL, Action.RECOVER), a)
    }

    @Test fun theSwitchWaitsOutAHandoverAndNeverRunsOffline() {
        assertEquals(false, StallPolicy.switchNow(2_000, offline = false))
        assertEquals(false, StallPolicy.switchNow(4_999, offline = false))
        assertEquals(true, StallPolicy.switchNow(5_000, offline = false))
        assertEquals(false, StallPolicy.switchNow(60_000, offline = true))
    }

    /** Lead, run 775f24d0 (path-dead-20: 2022 ms). At the publisher's [AckWatch.STEP_MS] grid, from a cut at any phase
     *  of the grid with the last reply arriving up to one RTT after it, DEAD comes within SILENT_MS + STEP_MS + RTT. */
    @Test fun atTheStepGridDeathIsDeclaredWithinTheBudgetWhateverThePhase() {
        val rtt = 60L
        for (phase in 0L until AckWatch.STEP_MS step 10) {
            val w = AckWatch()
            val cut = 10_000L + phase
            var sent = 0L; var recv = 0L; var t = 0L; var dead = -1L
            while (t < 20_000 && dead < 0) {
                sent += 10
                if (t <= cut + rtt) recv += 3                      // replies to what went out before the cut
                if (w.sample(sent, recv, t) == DEAD) dead = t
                t += AckWatch.STEP_MS
            }
            assertTrue("phase $phase: dead at ${dead - cut} ms after the cut", dead - cut <= AckWatch.SILENT_MS + AckWatch.STEP_MS + rtt)
        }
    }

    /** The finer grid cannot turn a healthy reply gap into a stall: a gap just under SILENT_MS, at every phase, while
     *  sending, is never DEAD (the threshold is unchanged; a finer grid only measures the same gap more closely). */
    @Test fun aReplyGapUnderTheThresholdIsNeverDeadAtAnyPhase() {
        val gap = AckWatch.SILENT_MS - AckWatch.STEP_MS
        for (phase in 0L until AckWatch.STEP_MS step 10) {
            val w = AckWatch()
            var sent = 0L; var recv = 0L; var t = phase
            var nextReply = 0L
            while (t < 30_000) {
                sent += 10
                if (t >= nextReply) { recv += 1; nextReply = t + gap }
                assertNotEquals("phase $phase at $t", DEAD, w.sample(sent, recv, t))
                t += AckWatch.STEP_MS
            }
        }
    }

    /** Lead, run 51949868154 (path-dead-2 never noticed, the receiver got nothing for 2 s): the cut drops only our
     *  direction, so the peer's lone probes still arrive. They acknowledge nothing new: the RTT does not move. */
    @Test fun loneProbesThatAcknowledgeNothingDoNotHideADeadPath() {
        assertDeadAfterOneWayCut(peerPacketsPerProbe = 1, everyMs = 300)
    }

    /** Lead, on 7bb6e246: arrivals prove nothing about our direction however many there are. 20 peer packets in
     *  every step with a frozen RTT (keep-alives, probes, anything the peer sends) must still be DEAD. */
    @Test fun manyPeerPacketsPerStepWithAFrozenRttAreStillDead() {
        assertDeadAfterOneWayCut(peerPacketsPerProbe = 20, everyMs = AckWatch.STEP_MS)
    }

    private fun assertDeadAfterOneWayCut(peerPacketsPerProbe: Long, everyMs: Long) {
        val w = AckWatch()
        var sent = 0L; var recv = 0L; var t = 0L; var rtt = 40_000L
        for (i in 0 until 50) { sent += 10; recv += 5; rtt += if (i % 2 == 0) 37 else -29; w.sample(sent, recv, t, rtt); t += 100 }
        val cut = t
        var dead = -1L
        while (t < cut + 3_000 && dead < 0) {
            sent += 3
            if ((t - cut) % everyMs == 0L) recv += peerPacketsPerProbe
            if (w.sample(sent, recv, t, rtt) == DEAD) dead = t // the RTT is frozen: no new packet acknowledged
            t += 100
        }
        assertTrue("dead ${dead - cut} ms after the cut", dead > 0 && dead - cut <= AckWatch.SILENT_MS + AckWatch.STEP_MS)
    }

    /** Real acknowledgements, even a single one per step, keep it alive: the smoothed RTT (microseconds) moves. */
    @Test fun acknowledgementsThatMoveTheRttKeepItAlive() {
        val w = AckWatch()
        var sent = 0L; var recv = 0L; var rtt = 40_000L
        for (i in 0 until 200) { sent += 10; recv += 1; rtt += if (i % 2 == 0) 50 else -40
            assertEquals(OK, w.sample(sent, recv, i * 100L, rtt)) }
    }

    /** "A 1.15 s reply gap is never dead" holds with the RTT too: each reply moves it. */
    @Test fun aReplyGapUnderTheThresholdIsNeverDeadWithRtt() {
        val gap = AckWatch.SILENT_MS - AckWatch.STEP_MS
        val w = AckWatch()
        var sent = 0L; var recv = 0L; var t = 0L; var next = 0L; var rtt = 40_000L
        while (t < 30_000) {
            sent += 10
            if (t >= next) { recv += 1; rtt += 11; next = t + gap }
            assertNotEquals("at $t", DEAD, w.sample(sent, recv, t, rtt))
            t += AckWatch.STEP_MS
        }
    }

    /** Lead, false alarms (1/3): mic only, about 47 small packets a second, on a very steady link. The RTT moves by a
     *  microsecond or more on nearly every ACK; even when several ACKs in a row leave it unchanged, an ACK that moves
     *  it within SILENT_MS keeps the link alive. Here: the RTT moves on only every 8th ACK (one every ~800 ms). */
    @Test fun micOnlyOnASteadyLinkIsNeverDead() {
        val w = AckWatch()
        var sent = 0L; var recv = 0L; var rtt = 20_000L; var acks = 0
        for (i in 0 until 600) {
            sent += if (i % 2 == 0) 5 else 4                       // ~47 audio packets a second
            recv += 1; acks++                                      // one ACK per step
            if (acks % 8 == 0) rtt += if (acks % 16 == 0) 1 else -1
            assertNotEquals("step $i", DEAD, w.sample(sent, recv, i * 100L, rtt))
        }
    }

    /** False alarms (2/3): a long delayed-ACK peer (max_ack_delay up to 1 s instead of 25 ms): one ACK a second,
     *  each moving the RTT. Never DEAD; SILENT between ACKs is expected and only holds units unconfirmed. */
    @Test fun aLongDelayedAckPeerIsNeverDead() {
        val w = AckWatch()
        var sent = 0L; var recv = 0L; var rtt = 60_000L
        for (i in 0 until 300) {
            sent += 10
            if (i % 10 == 0) { recv += 1; rtt += if (i % 20 == 0) 900 else -700 }
            assertNotEquals("step $i", DEAD, w.sample(sent, recv, i * 100L, rtt))
        }
    }

    /** False alarms (3/3): the first second after connecting. No RTT yet (null), then the transport's initial
     *  default (kInitialRtt, 333 ms in RFC 9002) that has not moved: any peer packet is evidence until the RTT first moves. */
    @Test fun theFirstSecondAfterConnectingIsNeverDeadOnAnUnmovedRtt() {
        val w = AckWatch()
        var sent = 0L; var recv = 0L
        for (i in 0 until 5) { sent += 10; recv += 2; assertEquals(OK, w.sample(sent, recv, i * 100L, null)) }
        for (i in 5 until 30) { sent += 10; recv += 2; assertEquals(OK, w.sample(sent, recv, i * 100L, 333_000)) }
        assertEquals(0L, w.unprovenSteps)
        // Once it has moved, an unmoved RTT is no longer evidence, and steps that only had arrivals are counted.
        sent += 10; recv += 2; assertEquals(OK, w.sample(sent, recv, 3_000, 41_000))
        for (i in 31 until 50) { sent += 10; recv += 2; w.sample(sent, recv, i * 100L, 41_000) }
        assertTrue(w.unprovenSteps > 0)
    }
}
