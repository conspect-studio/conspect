package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicInteger

class FrameHandoffTest {
    private class Frame : AutoCloseable {
        var closes = 0
        override fun close() { closes++ }
    }
    private val gate = LiveOptIn().apply { activate() }
    private val tasks = mutableListOf<() -> Unit>()
    private val seen = mutableListOf<Frame>()
    private fun handoff() = FrameHandoff<Frame>(gate, { tasks.add(it) }) { seen.add(it) }

    @Test fun stopBeforeDispatchDiscardsEvenTheAcceptedFrame() {
        val adapter = handoff()
        val first = Frame()
        adapter.offer(first)
        assertEquals(0, first.closes)
        gate.stop()
        tasks.single().invoke()
        val late = Frame()
        adapter.offer(late)
        assertEquals(1, tasks.size)
        assertEquals(1, first.closes)
        assertEquals(1, late.closes)
        assertTrue(seen.isEmpty())
    }

    @Test fun stalledConsumerNeverBackpressuresTheCameraOrBuildsAQueue() {
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val delivered = AtomicInteger()
        val adapter = FrameHandoff<Frame>(gate, { tasks.add(it) }) {
            entered.countDown()
            if (release.await(5, SECONDS)) delivered.incrementAndGet()
        }
        val first = Frame()
        adapter.offer(first)
        val worker = Thread { tasks.single().invoke() }.apply { start() }
        try {
            assertTrue(entered.await(2, SECONDS))
            repeat(5000) { val extra = Frame(); adapter.offer(extra); assertEquals(1, extra.closes) }
            assertEquals(1, tasks.size)
            assertEquals(0, first.closes)
        } finally {
            release.countDown()
            worker.join(5000)
        }
        assertEquals(1, delivered.get())
        assertEquals(1, first.closes)
        adapter.offer(Frame())
        assertEquals(2, tasks.size)
        tasks.last().invoke()
        assertEquals(2, delivered.get())
    }

    @Test fun failedDispatchAndConsumerEachRevokeOnlyTheLiveLeg() {
        for (mode in 0..2) {
            val optIn = LiveOptIn().apply { activate() }
            val frame = Frame()
            val adapter = FrameHandoff<Frame>(optIn, {
                when (mode) {
                    0 -> false
                    1 -> error("worker closed")
                    else -> tasks.add(it)
                }
            }) { error("consumer failed") }
            adapter.offer(frame)
            if (mode == 2) tasks.single().invoke()
            assertTrue(optIn.revoked)
            assertEquals(1, frame.closes)
        }
    }
}
