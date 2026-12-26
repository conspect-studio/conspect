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
        val w = AckWatch()
        var sent = 0L; var recv = 0L; var t = 0L; var rtt = 40_000L
        for (i in 0 until 50) { sent += 10; recv += 5; rtt += if (i % 2 == 0) 37 else -29; w.sample(sent, recv, t, rtt, 0); t += 100 }
        val cut = t
        var dead = -1L
        while (t < cut + 3_000 && dead < 0) {
            sent += 3
            if ((t - cut) % 300 == 0L) recv += 1                // a probe or PING from the peer, every 300 ms
            if (w.sample(sent, recv, t, rtt, 0) == DEAD) dead = t // the RTT is frozen: no new packet acknowledged
            t += 100
        }
        assertTrue("dead ${dead - cut} ms after the cut", dead > 0 && dead - cut <= AckWatch.SILENT_MS + AckWatch.STEP_MS)
    }

    /** ...while real acknowledgements, even a single one per step, keep it alive: the RTT moves with each. */
    @Test fun acknowledgementsThatMoveTheRttKeepItAlive() {
        val w = AckWatch()
        var sent = 0L; var recv = 0L; var rtt = 40_000L
        for (i in 0 until 200) { sent += 10; recv += 1; rtt += if (i % 2 == 0) 50 else -40
            assertEquals(OK, w.sample(sent, recv, i * 100L, rtt, 0)) }
    }

    /** A burst of peer packets in one step is acknowledgements even with an unchanged RTT; declared losses count too. */
    @Test fun aBurstOrNewLossesCountAsHeard() {
        val w = AckWatch()
        w.sample(0, 0, 0, 40_000, 0)
        var t = 0L
        for (i in 1..30) { t += 100; assertEquals(OK, w.sample(10L * i, 4L * i, t, 40_000, 0)) }
        val v = AckWatch(); v.sample(0, 0, 0, 40_000, 0)
        for (i in 1..30) assertEquals(OK, v.sample(10L * i, 1L * i, 100L * i, 40_000, i.toLong()))
    }

    /** "A 1.15 s reply gap is never dead" holds with the RTT too: each reply moves it. */
    @Test fun aReplyGapUnderTheThresholdIsNeverDeadWithRtt() {
        val gap = AckWatch.SILENT_MS - AckWatch.STEP_MS
        val w = AckWatch()
        var sent = 0L; var recv = 0L; var t = 0L; var next = 0L; var rtt = 40_000L
        while (t < 30_000) {
            sent += 10
            if (t >= next) { recv += 1; rtt += 11; next = t + gap }
            assertNotEquals("at $t", DEAD, w.sample(sent, recv, t, rtt, 0))
            t += AckWatch.STEP_MS
        }
    }
}
