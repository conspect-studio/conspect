package studio.conspect.cast.tv

/**
 * Joins the two signs of loss on one SRT connection: libsrt's receive-drop counter ([drops]) and a continuity gap
 * found by the [TsIdrFilter]. [onLoss] is told once per recovery.
 *
 * libsrt counts a drop before it delivers the message after it. The counter is a native call, so it is read once per
 * picture, before the held picture is released, and not for every message.
 */
class SrtLossGuard(
    private val drops: () -> Int,
    private val onLoss: () -> Unit,
) {
    private val filter = TsIdrFilter(::droppedSinceLast)
    private var lastDrops = 0

    fun process(buf: ByteArray, n: Int): ByteArray {
        val before = filter.recoveries
        val out = filter.process(buf, 0, n)
        repeat(filter.recoveries - before) { onLoss() }
        return out
    }

    private fun droppedSinceLast(): Boolean = try {
        val total = drops()
        (total > lastDrops).also { lastDrops = total }
    } catch (e: Exception) {
        false // statistics are advisory
    }
}
