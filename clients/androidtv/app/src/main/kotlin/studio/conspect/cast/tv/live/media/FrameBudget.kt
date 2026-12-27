package studio.conspect.cast.tv.live.media

/**
 * Synthetic frames own no camera buffer. Absorb short codec stalls on the producer thread, but share one deadline
 * across ISO, live and any hand-off. The ISO can use at most two thirds, so live still has a chance to get an input.
 * Camera images never use this path: they still poll without waiting. No queue, timestamp change or frame replay.
 */
internal class FrameBudget(private val limitMs: Long, private val nowNs: () -> Long = System::nanoTime) {
    private val startNs = nowNs()

    fun remainingMs(): Long = (limitMs * 1_000_000L - (nowNs() - startNs)).coerceAtLeast(0L) / 1_000_000L
    fun isoWaitMs(): Long = minOf(limitMs * 2 / 3, remainingMs())

    companion object {
        /** Three frame periods, never more than 100 ms even on a low-rate step. */
        fun forRate(fps: Int): Long = minOf(100L, 3_000L / fps)
    }
}
