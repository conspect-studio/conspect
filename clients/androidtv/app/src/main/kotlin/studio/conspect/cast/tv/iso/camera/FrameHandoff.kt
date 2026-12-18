package studio.conspect.cast.tv.iso.camera

import java.util.concurrent.atomic.AtomicBoolean

/**
 * Takes ownership from a dedicated image drain. At most one frame pending OR in use;
 * discard arrivals while busy. [post] must enqueue asynchronously, never inline, and
 * run accepted tasks exactly once before reader shutdown. False/throw means not queued.
 * [consume] borrows the frame only until return. Stop cannot retract an in-progress
 * borrow: any subsequent output must independently recheck consent and authorization.
 */
internal class FrameHandoff<T : AutoCloseable>(
    private val gate: LiveOptIn,
    private val post: (() -> Unit) -> Boolean,
    private val consume: (T) -> Unit,
) {
    private val busy = AtomicBoolean()

    fun offer(frame: T) {
        if (!gate.acceptingFrames || !busy.compareAndSet(false, true)) {
            release(frame)
            return
        }
        val queued = try {
            post {
                try {
                    if (gate.acceptingFrames) consume(frame)
                } catch (_: Exception) {
                    gate.stop()
                } finally {
                    finish(frame)
                }
            }
        } catch (_: Exception) {
            false
        }
        if (!queued) {
            try { gate.stop() } finally { finish(frame) }
        }
    }

    private fun finish(frame: T) {
        try { release(frame) } finally { busy.set(false) }
    }

    private fun release(frame: T) {
        try { frame.close() } catch (_: Exception) { gate.stop() }
    }
}
