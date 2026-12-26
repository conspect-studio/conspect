package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.atomic.AtomicInteger

/** Run 51959080246: a codec's memory must never go while another thread is writing into it. */
class UseGateTest {
    @Test fun releaseWaitsForTheUserInsideAndRunsOnce() {
        val g = UseGate(); val released = AtomicInteger()
        assertTrue(g.enter())
        g.close { released.incrementAndGet() }
        assertEquals(0, released.get())           // the camera thread is still copying
        assertFalse(g.enter())                    // nobody new gets in
        g.exit()
        assertEquals(1, released.get())
        g.close { released.incrementAndGet() }
        assertEquals(1, released.get())
    }

    @Test fun aSecondCloseWhileAUserIsInsideNeverReplacesTheFirstRelease() {
        val g = UseGate(); val ran = mutableListOf<String>()
        assertTrue(g.enter())
        g.close { ran += "first" }
        g.close { ran += "second" }
        g.exit()
        assertEquals(listOf("first"), ran)
    }

    @Test fun theUserInsideMayCloseAndTheReleaseRunsAtItsExitOnItsThread() {
        val g = UseGate(); var ranOn: Thread? = null
        val t = Thread {
            g.use(Unit) {
                g.close { ranOn = Thread.currentThread() }   // re-entrant: no wait, no lock
                assertEquals(null, ranOn)
            }
        }
        t.start(); t.join(2_000)
        assertFalse(t.isAlive)
        assertEquals(t, ranOn)
    }

    @Test fun aReleaseThatClosesAgainFromInsideItselfDoesNotLoop() {
        val g = UseGate(); var n = 0
        g.close { n++; g.close { n += 10 } }
        assertEquals(1, n)
    }

    @Test fun releaseWithNobodyInsideRunsAtOnce() {
        val g = UseGate(); var r = 0
        g.close { r++ }
        assertEquals(1, r)
        assertEquals(-1, g.use(-1) { 7 })
    }

    @Test fun underContentionNoUseEverOverlapsTheRelease() {
        repeat(200) {
            val g = UseGate(); val inside = AtomicInteger(); val bad = AtomicInteger(); val released = AtomicInteger()
            val go = CountDownLatch(1)
            val users = (1..4).map { Thread { go.await(); repeat(2_000) { g.use(Unit) {
                inside.incrementAndGet(); if (released.get() != 0) bad.incrementAndGet(); inside.decrementAndGet() } } } }
            users.forEach { it.start() }
            go.countDown()
            g.close { if (inside.get() != 0) bad.incrementAndGet(); released.incrementAndGet() }
            users.forEach { it.join() }
            assertEquals(0, bad.get()); assertEquals(1, released.get())
        }
    }
}
