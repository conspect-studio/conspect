package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * Lead (#1070, (d)): with real threads, one encoder blocked for 2 s costs the other stream 0 frames and ingest 0
 * skips, for live and for ISO. Draw callbacks stand in for GL in this fan-out prototype; the current live rig uses YUV.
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
        for ((name, depth) in depths) assertTrue(fan.add(name, depth, { e, _ ->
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
        assertTrue(fan.add("iso", 2, { e, _ -> if (e.frame == 5L) Thread.sleep(400); "readIso${e.slot}" }, pool = "iso"))
        assertTrue(fan.add("live", 1, { e, _ -> liveDrawn += e.frame; "readLive${e.slot}" }, pool = "live"))
        assertTrue(fan.add("preview", 1, { _, _ -> null }, pool = "live"))
        assertTrue(!fan.add("extra", 1, { _, _ -> null }, pool = "live"))     // the live pool is sized for 2 streams here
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
        assertTrue(fan.add("live", 1, { e, _ -> liveDrawn += e.frame; null }, pool = "live"))
        assertTrue(fan.add("preview", 1, { _, _ -> null }, pool = "live"))
        // The allocation runs elsewhere (300 ms, as a big pool's clear and glFinish might); frames keep coming.
        val allocated = Thread { Thread.sleep(300); val iso = FrameQueues(FrameQueues.needed(listOf(4)))
            assertTrue(fan.addPool("iso", iso)); assertTrue(fan.add("iso", 4, { e, _ -> isoDrawn += e.frame; null }, pool = "iso")) }
        assertTrue(!fan.add("iso", 4, { _, _ -> null }, pool = "iso"))       // no pool yet
        allocated.start()
        for (f in 0L until 30) { fan.frame(f, f, { _, _, _ -> null }); Thread.sleep(33) }
        allocated.join()
        Thread.sleep(100)
        fan.stopAll()
        assertEquals((0L until 30).toList(), liveDrawn.toList())
        assertTrue("iso began after its pool: ${isoDrawn.firstOrNull()}", isoDrawn.isNotEmpty() && isoDrawn.first() >= 5)
    }
}

/**
 * Lead (#1156, correction 2): a paced encoder stream keeps its rate through a camera switch's gap by repeating the
 * last picture; the preview is not paced. Real threads, a 15 fps camera and a 400 ms gap.
 */
class PacedFanOutTest {
    @Test fun aPacedStreamHoldsThirtyThroughASlowCameraAndAGap() {
        val q = FrameQueues(FrameQueues.needed(listOf(2, 1)))
        val fan = FanOut(q)
        val pts = Collections.synchronizedList(ArrayList<Long>())
        val previewFrames = Collections.synchronizedList(ArrayList<Long>())
        assertTrue(fan.add("live", 2, { _, p -> pts += p; null }, pacer = FramePacer(30)))
        assertTrue(fan.add("preview", 1, { e, _ -> previewFrames += e.frame; null }))
        val t0 = System.nanoTime()
        var f = 0L
        // 2 s at 15 fps, a 400 ms gap (the switch), 1 s at 15 fps. Capture time = now.
        fun runFor(ms: Long, fps: Int) {
            val end = System.nanoTime() + ms * 1_000_000
            while (System.nanoTime() < end) { fan.frame(f++, System.nanoTime(), { _, _, _ -> null }); Thread.sleep(1000L / fps) }
        }
        runFor(2000, 15); Thread.sleep(400); runFor(1000, 15)
        Thread.sleep(50)
        val counts = fan.paceCounts("live")!!
        fan.stopAll()
        val list = pts.toList()
        val span = (list.last() - list.first()) / 1e9
        val rate = (list.size - 1) / span
        assertTrue("rate $rate over $span s, counts $counts", kotlin.math.abs(rate - 30) < 1.5)
        assertTrue("times only rise", list.zipWithNext().all { (a, b) -> b > a })
        assertTrue("repeats ${counts.second}", counts.second > 40)
        assertTrue("preview is not paced: ${previewFrames.size} of $f", previewFrames.size.toLong() in (f - 3)..f)
        assertEquals(q.slots, q.freeSlots())
        assertTrue(t0 > 0)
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
