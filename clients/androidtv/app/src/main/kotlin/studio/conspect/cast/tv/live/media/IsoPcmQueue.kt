package studio.conspect.cast.tv.live.media

/** Audio-handler confined. Allow startup stalls up to 64 AAC blocks (128 KiB mono PCM).
 * After five seconds of input and backlog drainage, keep the original 32-block steady-state bound. */
internal class IsoPcmQueue<T> {
    private val fifo = ArrayDeque<T>()
    private var limit = 64
    private var startupLeft = 235 // ceil(5 s * 48,000 samples/s / 1,024 samples)
    fun isNotEmpty() = fifo.isNotEmpty()
    /** Consumes the FIFO prefix for which a downstream codec input is available. */
    fun drainTo(consume: (T) -> Boolean): Boolean {
        while (fifo.isNotEmpty() && consume(fifo.first())) {
            fifo.removeFirst()
            consumed++
        }
        return fifo.isEmpty()
    }
    fun discardAll(): Int = fifo.size.also { fifo.clear() }

    /** True only when the oldest block was discarded. Never block the mic. */
    fun offer(block: T): Boolean {
        if (startupLeft > 0) startupLeft--
        val dropped = fifo.size == limit
        if (dropped) fifo.removeFirst()
        fifo.addLast(block)
        return dropped
    }

    fun removeFirst(): T {
        val block = fifo.removeFirst()
        if (startupLeft == 0 && fifo.size <= 32) limit = 32
        return block
    }
}
