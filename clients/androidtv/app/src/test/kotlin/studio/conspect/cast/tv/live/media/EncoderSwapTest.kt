package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead (#1070 rule 4): a live size step is make before break; no frame lost or sent twice across it. */
class EncoderSwapTest {
    private class Enc(val name: String)
    private val wire = ArrayList<Pair<String, Long>>()
    private val released = ArrayList<String>()
    private val asked = ArrayList<String>()
    private val handoffs = ArrayList<EncoderSwap.Handoff>()
    private var now = 0L
    private val swap = EncoderSwap<Enc>({ released += it.name }, { asked += it.name }, { now }, maxBuffered = 5) { handoffs += it }
    private val a = Enc("a"); private val b = Enc("b")
    private val f = 33_333L

    private fun out(e: Enc, i: Int, key: Boolean = false) = swap.output(e, i * f, key) { wire += e.name to i * f }

    @Test fun theCutIsByMediaTimeAndNothingIsLostOrDoubled() {
        swap.begin(a)
        for (i in 0..9) out(a, i, key = i == 0)
        now = 100; swap.begin(b)
        assertEquals(listOf(a, b), swap.targets())
        // The new encoder runs ahead (its frames 10, 11 are not keys); its first key is frame 12.
        out(b, 10); out(b, 11); out(b, 12, key = true); out(b, 13)
        // The old one still covers 10 and 11; its 12 completes the hand-off.
        out(a, 10); out(a, 11); now = 400; out(a, 12); out(a, 13)
        out(b, 14)
        assertEquals((0..14).map { it * f }, wire.map { it.second })
        assertEquals(List(12) { "a" } + List(3) { "b" }, wire.map { it.first })
        assertEquals(listOf("a"), released)
        assertSame(b, swap.current); assertNull(swap.next)
        assertEquals(EncoderSwap.Handoff(300, f, forced = false), handoffs.single())
    }

    @Test fun aFirstKeyAlreadyCoveredAsksForAFreshOne() {
        swap.begin(a); for (i in 0..5) out(a, i, key = i == 0)
        swap.begin(b)
        assertFalse(out(b, 4, key = true))
        assertEquals(listOf("b"), asked)
        out(b, 7, key = true); out(a, 6); out(a, 7)
        assertEquals((0..7).map { it * f }, wire.map { it.second })
    }

    @Test fun aStalledOldEncoderIsForcedOutAfterTheBuffer() {
        swap.begin(a); out(a, 0, key = true)
        swap.begin(b)
        for (i in 1..6) { now += 10; out(b, i, key = i == 1) }
        assertEquals(listOf("a"), released)
        assertTrue(handoffs.single().forced)
        assertEquals((0..6).map { it * f }, wire.map { it.second })
    }

    /** Lead: the old encoder silent 300 ms while the new one holds its key finishes the hand-off then. */
    @Test fun anOldEncoderSilentFor300msIsForcedOutAndTheGapIsCounted() {
        swap.begin(a); out(a, 0, key = true)
        now = 1_000; swap.begin(b)
        now = 1_100; out(a, 1)
        now = 1_200; out(b, 3, key = true)   // a key past what went out; the old one should cover 2
        assertSame(a, swap.current)
        now = 1_400; out(b, 4)               // 300 ms since the old one's last unit
        assertSame(b, swap.current)
        val h = handoffs.single()
        assertTrue(h.forced)
        assertEquals(2 * f, h.gapUs)         // frame 2 never went out: one frame missing, forced or not
        assertEquals(listOf(0L, f, 3 * f, 4 * f), wire.map { it.second })
    }

    @Test fun settleWithoutAKeyKeepsTheOldOne() {
        swap.begin(a); out(a, 0, key = true)
        swap.begin(b); out(b, 1)
        assertEquals(0L, swap.pendingMs())
        assertFalse(swap.settle())
        assertSame(a, swap.current); assertEquals(listOf("b"), released); assertTrue(handoffs.isEmpty())
        out(a, 1); assertEquals(2, wire.size)
    }

    @Test fun aFailedNextIsDroppedAndSetReleasesBoth() {
        swap.begin(a); swap.begin(b)
        swap.dropNext(b); assertEquals(listOf("b"), released); assertSame(a, swap.current)
        val c = Enc("c"); swap.begin(c); swap.set(null)
        assertEquals(listOf("b", "a", "c"), released)
        assertTrue(swap.targets().isEmpty())
    }

    @Test fun aSecondStepDuringAHandoffReplacesTheNextOne() {
        swap.begin(a); out(a, 0, key = true)
        swap.begin(b); val c = Enc("c"); swap.begin(c)
        assertEquals(listOf("b"), released); assertEquals(listOf(a, c), swap.targets())
    }

    /** Lead (run 51983225529): a hand-off with no usable key says what the new encoder did, for the failure line. */
    @Test fun theNextEncodersCountsSayWhyNoKeyWasUsable() {
        swap.begin(a)
        for (i in 0..9) out(a, i, key = i == 0)
        now = 100; swap.begin(b)
        assertTrue(swap.awaitingKey)
        now = 160; out(b, 8, key = true)   // already covered by a: refused, a fresh key asked
        out(b, 9); out(b, 10)
        assertEquals(EncoderSwap.NextStats(units = 3, keys = 1, covered = 1, firstUnitMs = 60), swap.nextStats())
        assertEquals(listOf("b"), asked)
        assertTrue(swap.awaitingKey)
        out(b, 11, key = true)
        assertFalse(swap.awaitingKey)
        now = 200; swap.begin(Enc("c"))
        assertEquals(EncoderSwap.NextStats(0, 0, 0, null), swap.nextStats())
    }

    /** Lead (on 902ba909): the hand-off's repeated asking for a key stops at the hand-off. */
    @Test fun askingForAKeyStopsOnceTheKeyIsUsableAndAfterTheHandoff() {
        swap.begin(a)
        for (i in 0..4) out(a, i, key = i == 0)
        swap.begin(b)
        assertTrue(swap.mayAskKey(b)); assertFalse(swap.mayAskKey(a))
        out(b, 6, key = true)                        // usable: the cut is set, no more asking
        assertFalse(swap.mayAskKey(b))
        out(a, 5); out(a, 6)                         // the hand-off completes
        assertSame(b, swap.current)
        assertFalse(swap.mayAskKey(b))               // the running encoder is never asked again by the hand-off
        assertFalse(swap.awaitingKey)
    }
}
