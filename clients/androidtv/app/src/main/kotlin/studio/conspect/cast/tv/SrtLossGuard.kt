package studio.conspect.cast.tv

/** Filters the messages of one SRT connection and tells its owner once per recovery. */
fun interface SrtGuard {
    fun process(buf: ByteArray, n: Int): ByteArray
}

/**
 * Finds loss by the packet sequence number of each message, and tells the [TsIdrFilter] exactly where it is.
 *
 * In live mode a message is one SRT packet, so a jump is a message that never arrived. The 4-bit TS counter cannot
 * replace this: it shows nothing after 16 lost packets. Nor can libsrt's drop total: its own thread advances it, so a
 * rise cannot be placed before or after the message just received.
 */
class SrtLossGuard(
    /** Sequence number of the message being processed. */
    private val sequence: () -> Int,
    private val onLoss: () -> Unit,
) : SrtGuard {
    private val filter = TsIdrFilter()
    private var last = -1

    override fun process(buf: ByteArray, n: Int): ByteArray {
        val before = filter.recoveries
        val seq = sequence()
        if (last >= 0 && seq != (last + 1) and MAX_SEQ) filter.messageLost()
        last = seq
        val out = filter.process(buf, 0, n)
        repeat(filter.recoveries - before) { onLoss() }
        return out
    }

    private companion object {
        const val MAX_SEQ = 0x7fffffff // SRT sequence numbers are 31 bits and wrap to 0
    }
}

/**
 * The fallback without sequences: a continuity gap of the video packets, or a rise of libsrt's receive-drop total
 * looked at after a message, at most every [STATS_EVERY_MS]. It can release a damaged picture when 15 or 16 packets
 * (modulo 16) are lost; [SrtLossGuard] is the one that cannot.
 */
class SrtDropGuard(
    private val drops: () -> Int,
    private val onLoss: () -> Unit,
    private val nowMs: () -> Long,
    private val filter: TsIdrFilter = TsIdrFilter(),
) : SrtGuard {
    private var lastDrops = 0
    private var lastStatsAtMs = 0L

    override fun process(buf: ByteArray, n: Int): ByteArray {
        val before = filter.recoveries
        val out = filter.process(buf, 0, n)
        if (filter.recoveries != before) onLoss()
        checkDrops()
        return out
    }

    private fun checkDrops() {
        val now = nowMs()
        if (now - lastStatsAtMs < STATS_EVERY_MS) return
        lastStatsAtMs = now
        try {
            val total = drops()
            if (total > lastDrops && filter.resync()) onLoss() // merged into a recovery already counted
            lastDrops = total
        } catch (e: Exception) {
            // statistics are advisory
        }
    }

    companion object {
        const val STATS_EVERY_MS = 250L
    }
}
