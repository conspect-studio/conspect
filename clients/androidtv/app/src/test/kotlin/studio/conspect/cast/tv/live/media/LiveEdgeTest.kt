package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer

class LiveEdgeTest {
    private fun inputs(n: Int, fromUs: Long = 0) = List(n) { fromUs + it * 21_333L }

    @Test fun withinTheBoundNothingIsDropped() {
        assertTrue(LiveEdge.plan(250, listOf(20L to false, 21L to false), inputs(5), 0).isEmpty)
    }

    /** Run c217e77b: 382 ms ahead, 161 ms pending behind a started head, only 1-3 trims. The head must not block. */
    @Test fun aStartedHeadDoesNotBlockTheTrim() {
        val pending = listOf(10L to true) + List(7) { 21L to false }   // 10 ms started + 147 ms not started
        val p = LiveEdge.plan(382, pending, inputs(10), 0)
        assertEquals(1, p.pendingFrom)
        assertEquals(7, p.pendingCount)                                 // all unstarted PCM goes
        assertEquals(4, p.inputCount)                                   // then the oldest coded frames: 85 ms of 21 ms units
        assertTrue("lands at or just above the target: dropped ${p.droppedMs}", 382 - p.droppedMs in LiveEdge.TARGET_MS..LiveEdge.TARGET_MS + 21)
    }

    @Test fun neverBelowTheTargetAndNeverTheNewestCodedFrame() {
        val p = LiveEdge.plan(1_000, emptyList(), inputs(10), 0)
        assertEquals(9, p.inputCount)                                   // only 9 can go, newest stays
        val q = LiveEdge.plan(300, List(10) { 21L to false }, emptyList(), 0)
        assertTrue(300 - q.droppedMs >= LiveEdge.TARGET_MS)
        assertTrue(300 - q.droppedMs < LiveEdge.TARGET_MS + 21)
    }

    @Test fun codedSpanComesFromTimestamps() {
        // 1024-sample frames at 44.1 kHz are 23.2 ms: the gaps count, not a fixed 21 ms.
        val p = LiveEdge.plan(400, emptyList(), List(20) { it * 23_220L }, 0)
        assertEquals((400 - 150) / 23, p.inputCount)
    }

    @Test fun pendingPcmStallPreservesHeadButBoundsAndDropsOldestTailBlocks() {
        val q = PendingPcmQueue()
        val head = pcm(8).apply { started = true }
        val oldest = pcm(8)
        val newer = pcm(8)
        q.add(head); q.add(oldest); q.add(newer)

        assertEquals(8, q.trim(16))
        assertEquals(listOf(head, newer), q.blocks.toList())
        assertEquals(16, q.bytes)
        // A zero-byte write while stalled leaves a bounded queue and the started head intact.
        assertEquals(0, q.trim(16))
        assertEquals(head, q.blocks.first())

        // On resumed writes, the head drains first, then retained tail, with exact byte accounting.
        q.consumed(8); q.blocks.first().buf.position(q.blocks.first().buf.limit()); q.blocks.removeFirst()
        assertEquals(8, q.bytes)
        q.consumed(8); q.blocks.first().buf.position(q.blocks.first().buf.limit()); q.blocks.removeFirst()
        assertEquals(0, q.bytes)
        assertTrue(q.blocks.isEmpty())
    }

    @Test fun clearResetsPublishedBacklogEvenWithAPartlyWrittenHead() {
        val q = PendingPcmQueue()
        val head = pcm(8).apply { started = true }
        q.add(head); q.add(pcm(8))
        head.buf.position(4); q.consumed(4)
        assertEquals(12, q.bytes)
        q.clear()
        assertEquals(0, q.bytes)
        assertTrue(q.blocks.isEmpty())
        q.add(pcm(8))
        assertEquals(8, q.bytes)
    }

    @Test fun liveEdgeEvictionUpdatesAccountingBeforeNextAdmission() {
        val q = PendingPcmQueue()
        val started = pcm(8).apply { started = true }
        val trimmed = pcm(8)
        q.add(started); q.add(trimmed)

        assertEquals(8, q.cut(1, 1))
        assertEquals(8, q.bytes)
        q.add(pcm(8))
        assertEquals(16, q.bytes)
        assertEquals(0, q.trim(16))
        assertEquals(2, q.blocks.size)
    }

    @Test fun liveEdgeCutRemovesMultipleBlocksBehindStartedHeadInOrder() {
        val q = PendingPcmQueue()
        val head = pcm(8).apply { started = true }
        val first = pcm(8)
        val second = pcm(8)
        val keep = pcm(8)
        q.add(head); q.add(first); q.add(second); q.add(keep)

        assertEquals(16, q.cut(1, 2))
        assertEquals(listOf(head, keep), q.blocks.toList())
        assertEquals(16, q.bytes)
    }

    private fun pcm(bytes: Int) = AudioDecoder.Pcm(ByteBuffer.allocate(bytes), 0)
}
