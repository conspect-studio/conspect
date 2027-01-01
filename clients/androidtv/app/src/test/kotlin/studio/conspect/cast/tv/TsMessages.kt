package studio.conspect.cast.tv

/**
 * A synthetic programme as the SRT sender frames it: seven 188-byte TS packets per message, so messages straddle
 * pictures, with an audio packet after every fourth video packet. Every tenth picture is an IDR.
 */
internal class TsMessages {
    private val pictures = PICTURES
    private val size = 10
    private val vpid = 0x100
    private val apid = 0x101

    val messages: List<ByteArray> = ArrayList<ByteArray>().also { packets ->
        var video = 0
        var audio = 0
        for (id in 0 until pictures) for (part in 0 until size) {
            packets += packet(vpid, video++, part == 0).also { p ->
                if (part == 0) byteArrayOf(0, 0, 1, 0xe0.toByte(), 0, 0, 1, if (id % GOP == 0) 5 else 1).copyInto(p, 4)
                p[20] = id.toByte()
                p[21] = part.toByte()
            }
            if (video % 4 == 0) packets += packet(apid, audio++, false)
        }
    }.chunked(7).map { m -> m.fold(ByteArray(0)) { a, b -> a + b } }

    private fun packet(pid: Int, counter: Int, start: Boolean) = ByteArray(188) { 0xff.toByte() }.also { p ->
        p[0] = 0x47
        p[1] = ((if (start) 0x40 else 0) or (pid shr 8)).toByte()
        p[2] = pid.toByte()
        p[3] = (0x10 or (counter and 15)).toByte()
    }

    /** The pictures in [out] in order, each with the parts that were released. */
    fun released(out: ByteArray): Map<Int, List<Int>> = out.toList().chunked(188)
        .filter { (it[1].toInt() and 0x1f shl 8 or (it[2].toInt() and 0xff)) == vpid }
        .groupBy({ it[20].toInt() }, { it[21].toInt() })

    /** The pictures with no packet in a [lost] message. */
    fun wholePictures(lost: Set<Int>): List<Int> = messages.indices.filter { it !in lost }
        .flatMap { released(messages[it]).entries }.groupBy({ it.key }, { it.value.size })
        .filterValues { it.sum() == size }.keys.sorted()

    /** What a decoder would be hurt by: an incomplete picture, or one whose reference was not released; else null. */
    fun problem(out: ByteArray): String? {
        val got = released(out)
        var intact = false
        for (id in 0 until pictures) {
            val parts = got[id]
            if (parts != null && parts != List(size) { it }) return "picture $id released with parts $parts"
            intact = parts != null && (intact || id % GOP == 0)
            if (parts != null && !intact) return "picture $id released without its reference"
        }
        return null
    }

    companion object {
        const val GOP = 10
        const val PICTURES = 40
    }
}
