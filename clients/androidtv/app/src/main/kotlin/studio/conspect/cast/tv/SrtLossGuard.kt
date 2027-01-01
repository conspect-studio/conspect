package studio.conspect.cast.tv

/**
 * Finds loss on one SRT connection by the packet sequence number of each message, and tells the [TsIdrFilter] exactly
 * where it is. [onLoss] is told once per recovery.
 *
 * In live mode a message is one SRT packet, so a jump is a message that never arrived. The 4-bit TS counter cannot
 * replace this: it shows nothing after 16 lost packets. Nor can libsrt's drop total: its own thread advances it, so a
 * rise cannot be placed before or after the message just received.
 */
class SrtLossGuard(
    /** Sequence number of the message being processed, or negative when unknown (then only the TS counter is used). */
    private val sequence: () -> Int,
    private val onLoss: () -> Unit,
) {
    private val filter = TsIdrFilter()
    private var last = UNKNOWN

    fun process(buf: ByteArray, n: Int): ByteArray {
        val before = filter.recoveries
        val seq = sequence()
        if (seq >= 0 && last >= 0 && seq != (last + 1) and MAX_SEQ) filter.messageLost()
        last = seq
        val out = filter.process(buf, 0, n)
        repeat(filter.recoveries - before) { onLoss() }
        return out
    }

    companion object {
        const val UNKNOWN = -1
        private const val MAX_SEQ = 0x7fffffff // SRT sequence numbers are 31 bits and wrap to 0
    }
}
