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
}
