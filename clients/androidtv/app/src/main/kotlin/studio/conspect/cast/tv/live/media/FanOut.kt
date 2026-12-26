package studio.conspect.cast.tv.live.media

import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit

/**
 * The threads of the planned camera fan-out (lead, #1070 GL outline A, (d)). The GL work sits behind [Ingest] and
 * [Draw] ([GlFanOut] does it on the device), so this class is what the stall tests run.
 * - One ingest call per camera frame on the caller's thread. It never waits: it acquires a slot or skips (counted),
 *   writes it, and publishes it to every stream.
 * - One render thread per stream. It wakes when its queue has a frame, draws it, and releases it with its read
 *   fence. A thread stuck in [Draw] (an encoder that stops taking input) holds only its own frame; its queue
 *   drops its oldest, and the other streams and ingest go on.
 * - Pools (lead, on 7b61bfee): an ISO above 1080p gets its own pool of ISO-size slots, and live, a hand-off's next
 *   live and preview share a pool of live-size slots. Ingest writes each frame once per pool (one more small draw).
 *   Each pool keeps its own fences: a slot's read fences are its own readers', and each pool's write has its own
 *   fence, so neither pool ever waits on the other. A pool with no free slot skips that frame for its streams only.
 * - Each stream's longest single draw is kept ([maxDrawMs]): the encoder's own stall, whatever its queue depth. A
 *   trial with a queue shorter than the stall it measures still measures the stall (lead's item 5).
 */
class FanOut(initial: Map<String, FrameQueues>, private val clockNs: () -> Long = System::nanoTime) {
    constructor(queues: FrameQueues) : this(mapOf(MAIN to queues))

    /**
     * Pools can come and go while frames flow (lead: an ISO started during a live broadcast). The ISO pool is
     * allocated and touched off the ingest thread, then added here; the frames before that go to the live pool only.
     */
    private val pools = java.util.concurrent.ConcurrentHashMap(initial)

    fun addPool(name: String, queues: FrameQueues): Boolean = pools.putIfAbsent(name, queues) == null

    /** Its streams must be removed first. */
    fun removePool(name: String) { pools.remove(name) }

    companion object { const val MAIN = "main" }

    /** Ingest's GL step for one pool: wait on [readFences] (GPU side), write the frame into [slot], return its write fence. */
    fun interface Ingest { fun write(pool: String, slot: Int, readFences: List<Any>): Any? }

    /**
     * A stream's GL step on its own thread: draw [e] (waiting on e.written, GPU side) stamped [ptsNs], and return
     * the read fence. A paced stream calls it again with the same [e] for a repeat.
     */
    fun interface Draw { fun draw(e: FrameQueues.Entry, ptsNs: Long): Any? }

    private class Worker(val name: String, val pool: FrameQueues, val draw: Draw, val pacer: FramePacer?) {
        val wake = Semaphore(0)
        @Volatile var maxDrawNs = 0L
        /** A paced stream keeps the last frame it showed, for repeats, until the next one is shown. */
        var held: FrameQueues.Entry? = null
        var heldFence: Any? = null
        @Volatile var stop = false
        var thread: Thread? = null
    }

    private val workers = java.util.concurrent.ConcurrentHashMap<String, Worker>()

    /** Starts a stream and its render thread; false when the pool cannot cover it (the caller keeps the present path). */
    /**
     * [pacer]: an encoder stream is paced (lead, #1156): exactly one picture per output slot at its rate, a repeat of
     * the last picture when the camera gave none in time (a dim camera, a camera switch's gap). The preview is not.
     */
    fun add(name: String, depth: Int, draw: Draw, onThreadEnd: () -> Unit = {}, pool: String = MAIN, pacer: FramePacer? = null): Boolean {
        val queues = pools[pool] ?: return false
        if (!queues.addStream(name, depth)) return false
        val w = Worker(name, queues, draw, pacer)
        w.thread = Thread({
            try {
                while (!w.stop) {
                    val due = pacer?.nextDueNs()
                    val waitMs = if (due == null) 100L else ((due - clockNs()) / 1_000_000).coerceIn(0, 100)
                    w.wake.tryAcquire(waitMs, TimeUnit.MILLISECONDS)
                    if (pacer == null) {
                        while (!w.stop) {
                            val e = queues.take(name) ?: break
                            queues.release(name, e.slot, timed(w) { w.draw.draw(e, e.sensorNs) })
                        }
                    } else paced(w, queues, pacer)
                }
            } finally {
                w.held?.let { queues.release(name, it.slot, w.heldFence) }; w.held = null
                onThreadEnd()
            }
        }, "fanout-$name").apply { isDaemon = true; start() }
        workers[name] = w
        return true
    }

    private fun timed(w: Worker, block: () -> Any?): Any? {
        val t0 = System.nanoTime()
        val fence = runCatching(block).getOrNull()
        w.maxDrawNs = maxOf(w.maxDrawNs, System.nanoTime() - t0)
        return fence
    }

    /**
     * One pass of a paced stream. Each queued frame goes through the pacer: a repeat it asks for redraws the held
     * frame; a shown frame replaces the held one (released first with its last read fence, so a stream never holds
     * two: the pool's reservation counts one drawn); a superseded one goes back unread. Then the clock: a slot
     * nobody filled is a repeat of the held frame. A Draw for a repeat returns the newer fence for the same slot;
     * the GL layer deletes the older one itself.
     */
    private fun paced(w: Worker, queues: FrameQueues, pacer: FramePacer) {
        while (!w.stop) {
            val e = queues.peek(w.name) ?: break
            val outs = pacer.onFrame(e.frame, e.sensorNs, clockNs())
            for (o in outs) if (o is FramePacer.Repeat) repeatHeld(w, o.ptsNs)
            val show = outs.lastOrNull() as? FramePacer.Show
            if (show == null) { queues.skip(w.name); continue }
            w.held?.let { queues.release(w.name, it.slot, w.heldFence) }
            w.held = null; w.heldFence = null
            val taken = queues.take(w.name) ?: break
            w.held = taken
            w.heldFence = timed(w) { w.draw.draw(taken, show.ptsNs) }
        }
        for (o in pacer.tick(clockNs())) repeatHeld(w, o.ptsNs)
    }

    private fun repeatHeld(w: Worker, ptsNs: Long) {
        val h = w.held ?: return
        w.heldFence = timed(w) { w.draw.draw(h, ptsNs) }
    }

    /**
     * Stops a stream: its thread ends after the frame it is drawing (the caller tears its EGL surface down on that
     * thread, in onThreadEnd, before releasing the codec). What it queued goes back to the pool at once. A thread
     * still stuck in a draw after [joinMs] has its frame returned without a read fence: the GL layer must not
     * release that codec's surface until the thread has ended.
     */
    fun remove(name: String, joinMs: Long = 2_000): Boolean {
        val w = workers.remove(name) ?: return false
        w.stop = true; w.wake.release()
        if (Thread.currentThread() !== w.thread) w.thread?.join(joinMs)
        w.pool.removeStream(name)
        return true
    }

    /** Shown, repeated and superseded frames of a paced stream (lead: superseded is 0 at 30 fps on air). */
    fun paceCounts(name: String): Triple<Long, Long, Long>? = workers[name]?.pacer?.let { Triple(it.shown, it.repeats, it.superseded) }

    /** The longest single draw of [name] so far, in ms: the encoder's stall as its own thread saw it. */
    fun maxDrawMs(name: String): Long? = workers[name]?.let { it.maxDrawNs / 1_000_000 }

    /** One camera frame, into every pool. Returns false when any pool skipped it (no free slot; counted there). */
    fun frame(frame: Long, sensorNs: Long, ingest: Ingest): Boolean {
        var all = true
        for ((name, queues) in pools) {
            val a = queues.acquire(frame)
            if (a == null) { all = false; continue }
            val written = try { ingest.write(name, a.slot, a.readFences) } catch (t: Throwable) {
                queues.abandon(a.slot, a.readFences); all = false; continue
            }
            queues.publish(a.slot, frame, sensorNs, written)
        }
        for (w in workers.values) w.wake.release()
        return all
    }

    fun stopAll() { for (n in workers.keys.toList()) remove(n) }
}


/**
 * An encoder's worst stall (lead, on 84e37842): the longest single draw into its input (a blocked swap), or the
 * longest gap between its outputs while it had input (an encoder that takes frames and gives none). The larger.
 */
class StallMeter {
    private var maxDrawNs = 0L
    private var maxOutGapNs = 0L
    private var lastOutNs = Long.MIN_VALUE

    @Synchronized fun drew(ns: Long) { if (ns > maxDrawNs) maxDrawNs = ns }

    /** An encoded unit came out at [nowNs]. */
    @Synchronized fun output(nowNs: Long) {
        if (lastOutNs != Long.MIN_VALUE && nowNs - lastOutNs > maxOutGapNs) maxOutGapNs = nowNs - lastOutNs
        lastOutNs = nowNs
    }

    /** The input stopped on purpose (pause, end): the next output gap is not a stall. */
    @Synchronized fun idle() { lastOutNs = Long.MIN_VALUE }

    @Synchronized fun worstMs(): Long = maxOf(maxDrawNs, maxOutGapNs) / 1_000_000
}
