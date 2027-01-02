package studio.conspect.cast.tv.live.media

/** Both codec callbacks share the recorder's output lock. Keep the first samples until both formats arrive. */
internal class IsoStartupSamples<T> {
    private val samples = ArrayDeque<T>()
    @Volatile var audioDropped = 0L
        private set
    @Volatile var videoDropped = 0L
        private set
    val soundLost: Boolean get() = audioDropped > 0
    val complete: Boolean get() = !soundLost && videoDropped == 0L

    fun offer(video: Boolean, sample: () -> T): Boolean {
        if (samples.size == 240) {
            if (video) videoDropped++ else audioDropped++
            return false
        }
        samples.addLast(sample())
        return true
    }

    fun drain(write: (T) -> Unit) {
        while (samples.isNotEmpty()) write(samples.removeFirst())
    }
}

/** Audio-handler confined. Allow startup stalls up to 64 AAC blocks (128 KiB mono PCM).
 * After five seconds of input and backlog drainage, keep the original 32-block steady-state bound. */
internal class IsoPcmQueue<T> {
    private val fifo = ArrayDeque<T>()
    private var limit = 64
    private var startupLeft = 235 // ceil(5 s * 48,000 samples/s / 1,024 samples)
    fun isNotEmpty() = fifo.isNotEmpty()
    fun size() = fifo.size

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

/** Audio-handler confined drain lifecycle. The codec callback supplies indices; EOS waits for one after FIFO drain. */
internal class IsoAudioDrain<T>(
    private val queue: IsoPcmQueue<T>,
    private val consume: (T, Int) -> Unit,
    private val end: (Int) -> Unit,
    /** Pulled for a free input when nothing is queued ([IsoSilenceFill]); not used after [timeout]. */
    private val fill: () -> T? = { null },
) {
    private val free = ArrayDeque<Int>()
    private var ending = false
    private var eosQueued = false
    private var timedOut = false
    val complete: Boolean get() = eosQueued
    var discarded: Int = 0
        private set

    /** Callback or PCM-post path: add an available input and advance the same lifecycle. */
    fun inputAvailable(index: Int) {
        if (!eosQueued) free.addLast(index)
        advance()
    }

    fun pcmPosted() = advance()

    /** Finish barrier marks ending before advancing all already-posted PCM. */
    fun finish() {
        ending = true
        advance()
    }

    private fun advance() {
        while (free.isNotEmpty() && !eosQueued) {
            val block = (if (queue.isNotEmpty()) queue.removeFirst() else if (timedOut) null else fill()) ?: break
            consume(block, free.removeFirst())
        }
        if (ending && !timedOut && queue.isNotEmpty()) return
        if (ending && !eosQueued && free.isNotEmpty()) {
            eosQueued = true
            end(free.removeFirst())
        }
    }

    /** Deadline path accounts/discards pending blocks; a free input can then carry EOS. */
    fun timeout(): Int {
        val count = queue.size()
        repeat(count) { queue.removeFirst() }
        discarded += count
        ending = true
        timedOut = true
        advance()
        return count
    }
}
