package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead (#1070, GL outline A, corrections 1 and 5): the bookkeeping of the camera fan-out. */
class FrameQueuesTest {
    private val pool = FrameQueues(FrameQueues.needed(listOf(1, 4, 1)))

    init {
        assertTrue(pool.addStream("live", 1)); assertTrue(pool.addStream("iso", 4)); assertTrue(pool.addStream("preview", 1))
    }

    private fun ingest(frame: Long): Boolean {
        val a = pool.acquire(frame) ?: return false
        pool.publish(a.slot, frame, frame * 33_333_333, "w$frame")
        return true
    }

    /** One stalled consumer (2 s at 30 fps) loses its own frames only: ingest and the other streams lose none. */
    @Test fun aStalledLiveLosesNothingForTheIso() = stall(stalled = "live", other = "iso")

    @Test fun aStalledIsoLosesNothingForTheLive() = stall(stalled = "iso", other = "live")

    private fun stall(stalled: String, other: String) {
        val got = ArrayList<Long>()
        for (f in 0L until 60) {
            assertTrue("frame $f skipped at ingest", ingest(f))
            pool.take(other)?.let { got += it.frame; pool.release(other, it.slot, "r") }
            pool.take("preview")?.let { pool.release("preview", it.slot, null) }
        }
        assertEquals((0L until 60).toList(), got)
        assertEquals(0L, pool.ingestSkips())
        assertEquals(0L, pool.counts(other)!!.dropped)
        val s = pool.counts(stalled)!!
        val depth = if (stalled == "iso") 4 else 1
        assertEquals(60L - depth, s.dropped)
        // It wakes up and gets the newest frames it kept.
        val left = generateSequence { pool.take(stalled)?.also { pool.release(stalled, it.slot, null) }?.frame }.toList()
        assertEquals((60L - depth until 60).toList(), left)
    }

    /** Correction 1: a slot comes back with every reader's fence; ingest gets them all before writing it again. */
    @Test fun aSlotIsRewrittenOnlyWithItsReadersFences() {
        val small = FrameQueues(FrameQueues.needed(listOf(1, 1)))
        small.addStream("a", 1); small.addStream("b", 1)
        val first = small.acquire(0)!!
        assertEquals(emptyList<Any>(), first.readFences)
        small.publish(first.slot, 0, 0, "w0")
        small.take("a")!!.let { assertEquals("w0", it.written); small.release("a", it.slot, "readA") }
        assertEquals(4, small.freeSlots())        // still held by b
        small.take("b")!!.let { small.release("b", it.slot, "readB") }
        // The oldest-freed slots come first; the reused one, freed last, comes after them with both fences.
        small.removeStream("a"); small.removeStream("b")
        val seen = List(5) { small.acquire(it + 1L)!!.also { a -> small.publish(a.slot, it + 1L, 0, null) } }
        assertEquals(first.slot, seen.last().slot)
        assertEquals(listOf("readA", "readB"), seen.last().readFences)
        assertTrue(seen.dropLast(1).all { it.readFences.isEmpty() })
    }

    @Test fun aPoolThatCannotCoverEveryStreamRefusesTheStream() {
        assertFalse(pool.addStream("live-next", 1))     // a hand-off needs its second live stream counted
        val sized = FrameQueues(FrameQueues.needed(listOf(1, 1, 4, 1)))
        assertTrue(sized.addStream("live", 1)); assertTrue(sized.addStream("iso", 4)); assertTrue(sized.addStream("preview", 1))
        assertTrue(sized.addStream("live-next", 1))
        assertFalse(sized.addStream("live", 1))
    }

    /** A removed stream gives back what it queued and what it was drawing (with that fence). */
    @Test fun removingAStreamReturnsItsSlots() {
        for (f in 0L until 3) ingest(f)
        val e = pool.take("live")!!
        pool.removeStream("live", mapOf(e.slot to "readLive"))
        pool.removeStream("iso"); pool.removeStream("preview")
        assertEquals(pool.slots, pool.freeSlots())
        assertNull(pool.take("live"))
    }

    /**
     * With the reservation, ingest always finds a slot, whatever the consumers do: every stream holding its full
     * queue and one frame being drawn still leaves the slot ingest writes. A pool too small is refused up front.
     */
    @Test fun withTheReservationIngestNeverSkips() {
        assertFalse(FrameQueues(2).addStream("a", 1))   // 1 queued + 1 drawn + 1 written > 2
        val held = listOf("live", "iso", "preview").associateWith { name -> ingest(it0()); pool.take(name)!! }
        for (f in 100L until 200) assertTrue(ingest(f))
        assertEquals(0L, pool.ingestSkips())
        held.forEach { (name, e) -> pool.release(name, e.slot, null) }
    }

    private var n = 0L
    private fun it0() = n++
}
