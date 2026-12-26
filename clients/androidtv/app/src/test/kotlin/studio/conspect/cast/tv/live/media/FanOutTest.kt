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
            assertTrue("frame $f skipped at ingest", fan.frame(f, f * 33_333_333, { _, _, _ -> "w" }))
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

    /**
     * Lead (on 7b61bfee): with an ISO pool and a live-size pool, each pool keeps its own fences and a stuck ISO costs
     * live nothing. The trial's queue (depth 2) is shorter than the 400 ms stall, and maxDrawMs still measures it.
     */
    @Test fun twoPoolsKeepTheirOwnFencesAndTheStallIsMeasuredByTheEncoderNotTheQueue() {
        val iso = FrameQueues(FrameQueues.needed(listOf(2)))
        val small = FrameQueues(FrameQueues.needed(listOf(1, 1)))
        val fan = FanOut(mapOf("iso" to iso, "live" to small))
        val writes = Collections.synchronizedList(ArrayList<String>())
        val liveDrawn = Collections.synchronizedList(ArrayList<Long>())
        assertTrue(fan.add("iso", 2, { e -> if (e.frame == 5L) Thread.sleep(400); "readIso${e.slot}" }, pool = "iso"))
        assertTrue(fan.add("live", 1, { e -> liveDrawn += e.frame; "readLive${e.slot}" }, pool = "live"))
        assertTrue(fan.add("preview", 1, { _ -> null }, pool = "live"))
        assertTrue(!fan.add("extra", 1, { _ -> null }, pool = "live"))     // the live pool is sized for 2 streams here
        for (f in 0L until 30) {
            fan.frame(f, f, { pool, slot, fences ->
                fences.forEach { val tag = it as String; assertTrue("$pool slot $slot got $tag", tag.startsWith(if (pool == "iso") "readIso" else "readLive")) }
                writes += "$pool$slot"; "w"
            })
            Thread.sleep(33)
        }
        Thread.sleep(200)
        val stall = fan.maxDrawMs("iso")!!
        val isoDropped = iso.counts("iso")!!.dropped
        fan.stopAll()
        assertEquals((0L until 30).toList(), liveDrawn.toList())
        assertEquals(0L, small.ingestSkips())
        assertTrue("iso dropped $isoDropped behind its short queue", isoDropped > 0)
        assertEquals(iso.slots, iso.freeSlots())
        assertTrue("measured stall $stall ms", stall >= 390)
    }

    /** Lead: an ISO started during live gets its pool added while frames flow; live loses nothing. */
    @Test fun anIsoPoolAddedWhileLiveRunsCostsLiveNothing() {
        val small = FrameQueues(FrameQueues.needed(listOf(1, 1)))
        val fan = FanOut(mapOf("live" to small))
        val liveDrawn = Collections.synchronizedList(ArrayList<Long>())
        val isoDrawn = Collections.synchronizedList(ArrayList<Long>())
        assertTrue(fan.add("live", 1, { e -> liveDrawn += e.frame; null }, pool = "live"))
        assertTrue(fan.add("preview", 1, { _ -> null }, pool = "live"))
        // The allocation runs elsewhere (300 ms, as a big pool's clear and glFinish might); frames keep coming.
        val allocated = Thread { Thread.sleep(300); val iso = FrameQueues(FrameQueues.needed(listOf(4)))
            assertTrue(fan.addPool("iso", iso)); assertTrue(fan.add("iso", 4, { e -> isoDrawn += e.frame; null }, pool = "iso")) }
        assertTrue(!fan.add("iso", 4, { _ -> null }, pool = "iso"))       // no pool yet
        allocated.start()
        for (f in 0L until 30) { fan.frame(f, f, { _, _, _ -> null }); Thread.sleep(33) }
        allocated.join()
        Thread.sleep(100)
        fan.stopAll()
        assertEquals((0L until 30).toList(), liveDrawn.toList())
        assertTrue("iso began after its pool: ${isoDrawn.firstOrNull()}", isoDrawn.isNotEmpty() && isoDrawn.first() >= 5)
    }
}

class StallMeterTest {
    @Test fun theLargerOfABlockedDrawAndAnOutputGap() {
        val m = StallMeter()
        m.drew(5_000_000); m.output(0); m.output(33_000_000)
        assertEquals(33L, m.worstMs())
        m.output(433_000_000)                       // took frames, gave nothing for 400 ms
        assertEquals(400L, m.worstMs())
        m.drew(500_000_000)
        assertEquals(500L, m.worstMs())
        m.idle(); m.output(10_000_000_000)          // a pause is not a stall
        assertEquals(500L, m.worstMs())
    }
}
