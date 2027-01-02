package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class IsoPcmQueueTest {
    @Test fun startupVideoOverflowInterruptsWithoutASoundWarning() {
        val q = IsoStartupSamples<Int>()
        repeat(240) { i -> assertTrue(q.offer(true) { i }) }
        assertTrue(q.complete)
        assertFalse(q.offer(true) { error("full") })
        q.drain { }
        assertFalse(q.complete)
        assertFalse(q.soundLost)
        assertEquals(1L, q.videoDropped)
        assertEquals(0L, q.audioDropped)
    }

    @Test fun encodedAudioOverflowRemainsVisibleAfterFileOpens() {
        val q = IsoStartupSamples<Int>()
        repeat(240) { i -> assertTrue(q.offer(i % 2 == 0) { i }) }
        assertFalse(q.offer(true) { error("full") })
        assertFalse(q.soundLost)
        assertFalse(q.offer(false) { error("full") })
        val saved = mutableListOf<Int>()
        q.drain { saved.add(it) }
        assertEquals((0 until 240).toList(), saved)
        assertTrue(q.soundLost)
        assertEquals(1L, q.audioDropped)
    }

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

    @Test fun drainWaitsForInputsAndOrdersPcmBeforeEos() {
        val q = IsoPcmQueue<Int>()
        val encoded = mutableListOf<Int>()
        val eos = mutableListOf<Int>()
        val drain = IsoAudioDrain(q, { block, _ -> encoded += block }, { eos += it })

        drain.inputAvailable(10) // codec callback arrives before finish barrier
        q.offer(1)
        q.offer(2)
        drain.pcmPosted()
        assertEquals(listOf(1), encoded)

        drain.finish() // no spare input remains; one block and EOS still await inputs
        assertTrue(eos.isEmpty())
        drain.inputAvailable(11)
        assertEquals(listOf(1, 2), encoded)
        assertTrue(eos.isEmpty())
        drain.inputAvailable(12)
        assertEquals(listOf(12), eos)
        assertTrue(drain.complete)
        drain.inputAvailable(13)
        assertEquals(listOf(12), eos)
    }

    @Test fun spareInputQueuesEosAfterPendingPcm() {
        val q = IsoPcmQueue<Int>()
        val encoded = mutableListOf<Int>()
        val eos = mutableListOf<Int>()
        val drain = IsoAudioDrain(q, { block, _ -> encoded += block }, { eos += it })
        q.offer(5)
        drain.inputAvailable(1)
        drain.inputAvailable(2)
        drain.finish()
        assertEquals(listOf(5), encoded)
        assertEquals(listOf(2), eos)
    }

    @Test fun timeoutCountsAndDiscardsPendingBlocksWithoutEos() {
        val q = IsoPcmQueue<Int>()
        val eos = mutableListOf<Int>()
        val drain = IsoAudioDrain(q, { _, _ -> error("no input was available") }, { eos += it })
        repeat(3) { q.offer(it) }
        drain.finish()
        assertEquals(3, drain.timeout())
        assertEquals(3, drain.discarded)
        assertFalse(q.isNotEmpty())
        assertTrue(eos.isEmpty())
        drain.inputAvailable(9)
        assertEquals(listOf(9), eos)
    }
}
