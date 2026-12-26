package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead (on 4e4a68f1): the rig's GL path, with a fake fan (the GL itself is proved on the emulator legs). */
class GlRigPathTest {
    private val events = ArrayList<String>()
    private val pendingPools = ArrayList<Pair<SlotPool, (Boolean) -> Unit>>()

    private inner class Fan(val pools: MutableList<SlotPool>) : GlFan<Any> {
        val streams = LinkedHashMap<String, Pair<String, () -> Unit>>()
        override val cameraSurface: Any? = null
        override var onFrame: ((Long) -> Unit)? = null
        override fun cameraSize(w: Int, h: Int) {}
        override fun addPool(pool: SlotPool, done: (Boolean) -> Unit) { events += "addPool ${pool.name}"; pendingPools += pool to { ok -> if (ok) pools += pool; done(ok) } }
        override fun removePool(name: String) {}
        override fun addStream(name: String, pool: String, depth: Int, surface: Any, w: Int, h: Int, fps: Int?,
                               onReleased: () -> Unit): Boolean {
            if (pools.none { it.name == pool }) return false
            events += "stream $name pool=$pool depth=$depth paced=${fps != null}"; streams[name] = pool to onReleased; return true
        }
        override fun removeStream(name: String): Boolean {
            val s = streams.remove(name) ?: return false
            events += "end $name"; s.second(); return true
        }
        override fun counts(name: String): FrameQueues.Counts? = null
        override fun maxDrawMs(name: String): Long? = null
        override fun paceCounts(name: String): Triple<Long, Long, Long>? = null
        override fun ingestSkips(pool: String): Long? = 0
        override fun release() { events += "release fan"; streams.keys.toList().forEach { removeStream(it) } }
    }

    private var fan: Fan? = null
    private val factory = GlFanFactory<Any> { _, _, pools, _ -> Fan(pools.toMutableList()).also { fan = it; events += "start ${pools.joinToString { it.name }}" } }
    private val path = GlRigPath<String, Any>(factory, { it.run() }, { e -> events += "codec $e" }, { null }, { events += "log ${it.take(20)}" })
    private val live = Triple(1280, 720, 30)
    /** The path never touches the Surface itself (it is a type parameter); any object stands in. */
    private val s = Any()

    @Test fun anEncoderStreamEndsBeforeItsCodecIsReleased() {
        path.start(live, null) {}
        assertTrue(path.attachEncoder("a", s, 1280, 720, 30))
        events.clear()
        path.releaseEncoder("a")
        assertEquals(listOf("end live0", "codec a"), events)
    }

    @Test fun anIsoStartedDuringLiveGetsItsOwnPoolOffIngestAndLiveIsUntouched() {
        path.start(live, null) {}
        path.attachEncoder("a", s, 1280, 720, 30)
        var attached: Boolean? = null
        path.attachIso(s, Triple(1280, 720, 30)) { attached = it }
        // The pool is being allocated elsewhere: nothing waited, live still has its stream and a hand-off can start.
        assertNull(attached)
        assertTrue(path.attachEncoder("b", s, 960, 540, 30))
        assertEquals(setOf("live0", "live1"), fan!!.streams.keys)
        pendingPools.single().second(true)
        assertEquals(true, attached)
        assertEquals(SlotPool.ISO to "stream iso pool=iso depth=${IsoPlan.depthFor(IsoPlan.UNMEASURED_STALL_MS, 30)} paced=false",
            fan!!.streams.getValue("iso").first to events.last { it.startsWith("stream iso") })
    }

    @Test fun anIsoAtTheStartIsInTheFirstAllocationAndUnpaced() {
        path.start(live, Triple(1280, 720, 30)) {}
        assertEquals("start main", events.first())
        var ok = false
        path.attachIso(s, Triple(1280, 720, 30)) { ok = it }
        assertTrue(ok); assertTrue(pendingPools.isEmpty())
        assertTrue(events.any { it.startsWith("stream iso pool=main") && it.endsWith("paced=false") })
        assertTrue(path.attachEncoder("a", s, 1280, 720, 30))
        assertTrue(events.any { it == "stream live0 pool=main depth=1 paced=true" })
    }

    @Test fun thePreviewGoingEndsOnlyItsStream() {
        path.preview(s)                     // before the fan: added at start
        path.start(live, null) {}
        path.attachEncoder("a", s, 1280, 720, 30)
        assertEquals(setOf("preview", "live0"), fan!!.streams.keys)
        path.preview(null)
        assertEquals(setOf("live0"), fan!!.streams.keys)
        path.preview(s)
        assertEquals(setOf("live0", "preview"), fan!!.streams.keys)
    }

    @Test fun aFailedEglSetupTurnsThePathOffForTheYuvPath() {
        val off = GlRigPath<String, Any>({ _, _, _, _ -> null }, { it.run() }, {}, { null }, { events += it })
        assertNull(off.start(live, null) {})
        assertFalse(off.usable)
        assertNull(off.start(live, null) {})   // not tried again
        assertTrue(events.any { it.contains("YUV path") })
    }

    @Test fun releaseEndsEveryStreamThenTheFan() {
        path.start(live, null) {}
        path.attachEncoder("a", s, 1280, 720, 30)
        events.clear()
        path.release()
        assertEquals("release fan", events.first())
        assertTrue(events.contains("codec a"))
        assertNull(path.fan)
    }
}
