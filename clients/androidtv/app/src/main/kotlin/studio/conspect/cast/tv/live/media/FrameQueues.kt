package studio.conspect.cast.tv.live.media

/**
 * The bookkeeping of the planned GL fan-out (lead, #1070, GL outline A with corrections 1 and 5). It is pure: no GL
 * and no Android, and it is not wired into the app yet. One camera stream is drawn into a pool of slots by the
 * ingest thread. Each consumer (live encoder, ISO encoder, preview) has its own bounded queue of slots, which its
 * own render thread takes from.
 *
 * - Ingest never waits. With no free slot the frame is skipped, and the skip is counted against the frame number.
 * - A full queue drops its oldest entry, which is counted for that stream. One consumer's stall therefore never
 *   delays another: its queue fills, its own frames drop, and the other queues go on.
 * - Slots are shared and refcounted. A slot returns to the pool when every consumer it went to has released it
 *   or dropped it.
 * - Two fences per slot. The ingest fence ("written before read") travels with the [Entry]. Each consumer leaves
 *   a fence after its draw ("read before rewritten"). [acquire] hands ingest all of them to wait on, GPU side,
 *   before it writes the slot again. The fence values here are opaque: the GL layer stores EGLSync handles.
 * - Reservation: the pool must hold every stream's depth plus the one entry each is drawing, plus the one ingest is
 *   writing. Since then no stream's slots can be taken by another, an ISO never loses frames to a slow live or
 *   preview. [addStream] refuses a stream the pool cannot cover. A live size step's make-before-break adds the
 *   next live encoder as a second live stream for the hand-off, so a pool must be sized with it counted. The ISO depth is chosen from measurement and the
 *   memory check, not fixed here.
 * - Slots are reused oldest-freed first, so their fences have had the most time to signal.
 *
 * Every method takes one short lock and never waits on anything else.
 */
class FrameQueues(val slots: Int) {
    init { require(slots >= 2) { "a pool needs at least 2 slots" } }

    /** One queued frame for one consumer: the slot, the camera's frame number and timestamp, and the ingest fence. */
    data class Entry(val slot: Int, val frame: Long, val sensorNs: Long, val written: Any?)

    /** A free slot for ingest, with the fences its last readers left; the GPU waits on them before writing. */
    data class Acquired(val slot: Int, val readFences: List<Any>)

    /** Per stream: frames put in its queue, taken by its consumer, and dropped (oldest first) because it was full. */
    data class Counts(val queued: Long, val taken: Long, val dropped: Long, val droppedFrames: List<Long>)

    private class Stream(val depth: Int) {
        val q = ArrayDeque<Entry>()
        val drawing = HashSet<Int>()
        var queued = 0L; var taken = 0L; var dropped = 0L
        val droppedFrames = ArrayList<Long>()
    }

    private val lock = Any()
    private val refs = IntArray(slots)
    private val fences = Array(slots) { ArrayList<Any>() }
    private val free = ArrayDeque<Int>().apply { for (i in 0 until slots) addLast(i) }
    private var writing = -1
    private val streams = LinkedHashMap<String, Stream>()
    private var ingestSkips = 0L
    private val skippedFrames = ArrayList<Long>()

    /** The pool size that covers these depths: each stream's depth plus the one it draws, plus one being written. */
    companion object {
        fun needed(depths: Collection<Int>): Int = depths.sumOf { it + 1 } + 1
        private const val KEEP = 64 // frame numbers kept per counter, for the log; the counts are exact
    }

    /** Adds a consumer (also the next live encoder of a hand-off). Refused when the pool would not cover every stream. */
    fun addStream(name: String, depth: Int): Boolean = synchronized(lock) {
        require(depth >= 1)
        if (name in streams) return false
        if (needed(streams.values.map { it.depth } + depth) > slots) return false
        streams[name] = Stream(depth); true
    }

    /** Removes a consumer: everything it held or queued is released (with no read fence for queued entries). */
    fun removeStream(name: String, drawFences: Map<Int, Any?> = emptyMap()) = synchronized(lock) {
        val s = streams.remove(name) ?: return@synchronized
        for (e in s.q) unref(e.slot, null)
        for (slot in s.drawing) unref(slot, drawFences[slot])
        s.q.clear(); s.drawing.clear()
    }

    /** Ingest wants a slot for [frame]. Null means no slot is free: the frame is skipped and counted. */
    fun acquire(frame: Long): Acquired? = synchronized(lock) {
        check(writing < 0) { "ingest writes one slot at a time" }
        val slot = free.removeFirstOrNull()
        if (slot == null) { ingestSkips++; if (skippedFrames.size < KEEP) skippedFrames += frame; return null }
        writing = slot
        val f = fences[slot].toList(); fences[slot].clear()
        Acquired(slot, f)
    }

    /**
     * Ingest has written [slot] (its fence [written]) and hands it to every current stream. A full queue drops its
     * oldest. A slot no stream took goes straight back to the pool.
     */
    fun publish(slot: Int, frame: Long, sensorNs: Long, written: Any?) = synchronized(lock) {
        check(slot == writing) { "publish the slot ingest acquired" }
        writing = -1
        val e = Entry(slot, frame, sensorNs, written)
        for (s in streams.values) {
            if (s.q.size >= s.depth) {
                val old = s.q.removeFirst()
                s.dropped++; if (s.droppedFrames.size < KEEP) s.droppedFrames += old.frame
                unref(old.slot, null)
            }
            s.q.addLast(e); s.queued++; refs[slot]++
        }
        if (refs[slot] == 0) free.addLast(slot)
    }

    /** Ingest could not write the slot it acquired (no frame after all): back to the pool, its fences kept. */
    fun abandon(slot: Int, fencesKept: List<Any>) = synchronized(lock) {
        check(slot == writing)
        writing = -1; fences[slot].addAll(fencesKept); free.addFirst(slot)
    }

    /** The consumer's render thread takes its next frame, or null when there is none. It draws it, then [release]s it. */
    fun take(stream: String): Entry? = synchronized(lock) {
        val s = streams[stream] ?: return null
        check(s.drawing.isEmpty()) { "release the frame drawn before taking the next" }
        val e = s.q.removeFirstOrNull() ?: return null
        s.taken++; s.drawing += e.slot; e
    }

    /** The next frame [stream] would take, without taking it (the pacer decides first), or null. */
    fun peek(stream: String): Entry? = synchronized(lock) { streams[stream]?.q?.firstOrNull() }

    /** A paced stream passes over its next frame (superseded by a newer one): back to the pool, never drawn. */
    fun skip(stream: String): Boolean = synchronized(lock) {
        val s = streams[stream] ?: return false
        val e = s.q.removeFirstOrNull() ?: return false
        s.taken++; unref(e.slot, null); true
    }

    /** The consumer has drawn [slot]; [readFence] is signalled when the GPU has finished reading it. */
    fun release(stream: String, slot: Int, readFence: Any?) = synchronized(lock) {
        val s = streams[stream] ?: return@synchronized
        if (s.drawing.remove(slot)) unref(slot, readFence)
    }

    fun counts(stream: String): Counts? = synchronized(lock) {
        streams[stream]?.let { Counts(it.queued, it.taken, it.dropped, it.droppedFrames.toList()) }
    }

    fun ingestSkips(): Long = synchronized(lock) { ingestSkips }
    fun skippedFrames(): List<Long> = synchronized(lock) { skippedFrames.toList() }
    fun freeSlots(): Int = synchronized(lock) { free.size }

    private fun unref(slot: Int, readFence: Any?) {
        if (readFence != null) fences[slot] += readFence
        if (--refs[slot] == 0) free.addLast(slot)
    }
}
