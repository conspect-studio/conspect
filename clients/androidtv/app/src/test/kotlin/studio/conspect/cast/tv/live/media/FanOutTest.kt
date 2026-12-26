package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * Lead (#1070, (d)): with real threads, one encoder blocked for 2 s costs the other stream 0 frames and ingest 0
 * skips, for live and for ISO. GL is replaced by the draw callbacks; the threading is the code that ships.
 */
class FanOutTest {
    @Test fun liveBlockedFor2sCostsTheIsoNothing() = blocked("live")

    @Test fun isoBlockedFor2sCostsTheLiveNothing() = blocked("iso")

    private fun blocked(stuck: String) {
        val depths = mapOf("live" to 1, "iso" to 16, "preview" to 1)
        val q = FrameQueues(FrameQueues.needed(depths.values))
        val fan = FanOut(q)
        val drawn = depths.keys.associateWith { Collections.synchronizedList(ArrayList<Long>()) }
        val release = CountDownLatch(1)
        for ((name, depth) in depths) assertTrue(fan.add(name, depth, { e ->
            if (name == stuck && e.frame == 10L) release.await(2, TimeUnit.SECONDS) // the encoder stops taking input
            Thread.sleep(2)                                                          // an ordinary draw
            drawn.getValue(name) += e.frame; "read$name"
        }))
        val other = if (stuck == "live") "iso" else "live"
        val frames = 90L                                                             // 3 s at 30 fps
        for (f in 0L until frames) {
            assertTrue("frame $f skipped at ingest", fan.frame(f, f * 33_333_333, { _, _ -> "w" }))
            Thread.sleep(33)
        }
        Thread.sleep(300)
        fan.stopAll()
        assertEquals(0L, q.ingestSkips())
        assertEquals((0L until frames).toList(), drawn.getValue(other).toList())
        val s = drawn.getValue(stuck)
        assertTrue("the stuck stream dropped frames: ${s.size}", s.size < frames)
        assertTrue("and it went on after the stall", s.last() == frames - 1)
        assertEquals(q.slots, q.freeSlots())
    }
}

/** Lead's correction 3: the repeat interval adds none for ordinary jitter, holds a slow camera's rate, stays monotonic. */
class RepeatAfterTest {
    private val after = repeatPreviousFrameAfterUs(30)

    @Test fun jitterOfTenMsAddsNoRepeats() {
        val rnd = java.util.Random(7)
        val cam = (0 until 300).map { it * 33_333L + rnd.nextInt(20_001) - 10_000 }.sorted()
        assertEquals(0, repeatModel(cam, after).count { it.second })
    }

    @Test fun aFifteenFpsCameraComesOutAtAboutThirtyAndTimesOnlyRise() {
        val cam = (0 until 150).map { it * 66_667L }                                  // 10 s at 15 fps
        val out = repeatModel(cam, after)
        assertTrue("got ${out.size}", out.size in 280..300)
        assertTrue(out.zipWithNext().all { (a, b) -> b.first > a.first })               // a late real frame after a repeat
    }
}
