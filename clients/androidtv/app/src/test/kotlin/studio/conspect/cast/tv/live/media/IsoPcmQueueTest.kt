package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class IsoPcmQueueTest {
    @Test fun earlyCodecStallPreservesEveryBlockInOrder() {
        val q = IsoPcmQueue<Int>()
        repeat(10) { assertFalse(q.offer(it)); assertEquals(it, q.removeFirst()) }
        repeat(34) { assertFalse(q.offer(it)) }
        repeat(34) { assertEquals(it, q.removeFirst()) }
        assertFalse(q.isNotEmpty())
    }

    @Test fun startupAndSteadyOverflowStayVisible() {
        val q = IsoPcmQueue<Int>()
        for (limit in listOf(64, 32)) {
            if (limit == 32) repeat(170) { assertFalse(q.offer(it)); assertEquals(it, q.removeFirst()) }
            repeat(limit) { assertFalse(q.offer(it)) }
            assertTrue(q.offer(limit))
            for (i in 1..limit) assertEquals(i, q.removeFirst())
        }
    }

    @Test fun finishDrainConsumesAdmittedBlocksInOrderBeforeEndMarker() {
        val q = IsoPcmQueue<Int>()
        repeat(4) { assertFalse(q.offer(it)) }
        val encoded = mutableListOf<Int>()
        val eos = mutableListOf("eos")
        val drained = q.drainTo { block -> encoded += block; true }
        assertTrue(drained)
        assertEquals(listOf(0, 1, 2, 3), encoded)
        assertFalse(q.isNotEmpty())
        eos += "after-drain"
        assertEquals(listOf("eos", "after-drain"), eos)
    }

    @Test fun finishDrainLeavesUnconsumedBlocksForExplicitDiscardAccounting() {
        val q = IsoPcmQueue<Int>()
        repeat(3) { assertFalse(q.offer(it)) }
        val drained = q.drainTo { it < 1 }
        assertFalse(drained)
        assertEquals(2, q.discardAll())
        assertFalse(q.isNotEmpty())
    }
}
