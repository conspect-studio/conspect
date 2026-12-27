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
}
