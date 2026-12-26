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
 */
class FanOut(private val queues: FrameQueues) {
    /** Ingest's GL step: wait on [readFences] (GPU side), write the frame into [slot], and return its write fence. */
    fun interface Ingest { fun write(slot: Int, readFences: List<Any>): Any? }

    /** A stream's GL step on its own thread: draw [e] (waiting on e.written, GPU side), and return the read fence. */
    fun interface Draw { fun draw(e: FrameQueues.Entry): Any? }

    private class Worker(val name: String, val draw: Draw) {
        val wake = Semaphore(0)
        @Volatile var stop = false
        var thread: Thread? = null
    }

    private val workers = java.util.concurrent.ConcurrentHashMap<String, Worker>()

    /** Starts a stream and its render thread; false when the pool cannot cover it (the caller keeps the present path). */
    fun add(name: String, depth: Int, draw: Draw, onThreadEnd: () -> Unit = {}): Boolean {
        if (!queues.addStream(name, depth)) return false
        val w = Worker(name, draw)
        w.thread = Thread({
            try {
                while (!w.stop) {
                    w.wake.tryAcquire(100, TimeUnit.MILLISECONDS)
                    while (!w.stop) {
                        val e = queues.take(name) ?: break
                        val fence = runCatching { w.draw.draw(e) }.getOrNull()
                        queues.release(name, e.slot, fence)
                    }
                }
            } finally { onThreadEnd() }
        }, "fanout-$name").apply { isDaemon = true; start() }
        workers[name] = w
        return true
    }

    /**
     * Stops a stream: its thread ends after the frame it is drawing (the caller tears its EGL surface down on that
     * thread, in onThreadEnd, before releasing the codec). What it queued goes back to the pool at once. A thread
     * still stuck in a draw after [joinMs] has its frame returned without a read fence: the GL layer must not
     * release that codec's surface until the thread has ended.
     */
    fun remove(name: String, joinMs: Long = 2_000) {
        val w = workers.remove(name) ?: return
        w.stop = true; w.wake.release()
        if (Thread.currentThread() !== w.thread) w.thread?.join(joinMs)
        queues.removeStream(name)
    }

    /** One camera frame. Returns false when it was skipped (no free slot), which is counted by [queues]. */
    fun frame(frame: Long, sensorNs: Long, ingest: Ingest): Boolean {
        val a = queues.acquire(frame) ?: return false
        val written = try { ingest.write(a.slot, a.readFences) } catch (t: Throwable) {
            queues.abandon(a.slot, a.readFences); return false
        }
        queues.publish(a.slot, frame, sensorNs, written)
        for (w in workers.values) w.wake.release()
        return true
    }

    fun stopAll() { for (n in workers.keys.toList()) remove(n) }
}

/**
 * Correction 3: KEY_REPEAT_PREVIOUS_FRAME_AFTER for the encoder surfaces. 1.5 frame intervals is too tight for
 * ±10 ms jitter: two frames 10 ms early then 10 ms late are 53.3 ms apart at 30 fps, past 50 ms. 1.75 intervals
 * (58.3 ms) adds no repeats for that, and a 15 fps camera still comes out at 30 (repeat at +58.3 ms, the real frame
 * at +66.7 ms). Not set yet: it goes in with the fan-out wiring.
 */
internal fun repeatPreviousFrameAfterUs(fps: Int): Long = 1_750_000L / fps

/**
 * The encoder's repeat rule as a model, for the tests: given the camera's frame times (us), the times of the output
 * frames (real ones, plus a repeat whenever no frame came for [afterUs] since the last output).
 */
internal fun repeatModel(cameraUs: List<Long>, afterUs: Long): List<Pair<Long, Boolean>> {
    val out = ArrayList<Pair<Long, Boolean>>()
    for (t in cameraUs) {
        while (out.isNotEmpty() && t - out.last().first > afterUs) out += (out.last().first + afterUs) to true
        out += t to false
    }
    return out
}
