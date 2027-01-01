package studio.conspect.cast.tv

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.IOException

/**
 * The player stops reading, libsrt discards, then reading resumes (#834). Pure JVM: a scripted link and drop counter
 * stand for the socket, so this does not prove libsrt's own buffer or the player's restart.
 */
class SrtStallRecoveryTest {
    private val vpid = 0x100
    private var cc = 0
    private var drops = 0
    private var losses = 0
    private var reads = 0

    /** One whole access unit; its first packet carries the NAL header, every packet carries [id]. */
    private fun unit(type: Int, id: Int, packets: Int = 2): List<ByteArray> = List(packets) { i ->
        ByteArray(188) { 0xff.toByte() }.also { p ->
            p[0] = 0x47
            p[1] = ((if (i == 0) 0x40 else 0) or (vpid shr 8)).toByte()
            p[2] = vpid.toByte()
            p[3] = (0x10 or cc).toByte()
            cc = (cc + 1) and 15
            if (i == 0) byteArrayOf(0, 0, 1, 0xe0.toByte(), 0, 0, 1, type.toByte()).copyInto(p, 4)
            p[20] = id.toByte()
        }
    }

    /** Runs [script] as the peer: each array is one message, each function is something that happens before the next. */
    private fun receive(script: List<Any>): List<Int> {
        val steps = ArrayDeque(script)
        val link = object : SrtLink {
            override fun recv(buf: ByteArray): Int {
                while (true) {
                    when (val step = steps.removeFirstOrNull() ?: throw IOException("end")) {
                        is ByteArray -> { step.copyInto(buf); return step.size }
                        else -> @Suppress("UNCHECKED_CAST") (step as () -> Unit)()
                    }
                }
            }
            override fun close() = Unit
        }
        val reader = SrtReader(link, SrtLossGuard({ reads += 1; drops }, { losses += 1 })::process)
        val packet = ByteArray(188)
        val ids = ArrayList<Int>()
        try {
            while (true) {
                var n = 0
                while (n < 188) n += reader.read(packet, n, 188 - n)
                ids += packet[20].toInt()
            }
        } catch (end: IOException) {
            return ids
        }
    }

    /**
     * Units 1 (IDR) and 2, a stall, [buffered] units libsrt still held, a loss of [lost] packets from the end of
     * the last of them, then [following]. libsrt counts the drop before it delivers the message after it.
     */
    private fun afterStall(lost: Int, vararg following: Pair<Int, Int>, buffered: List<Int> = emptyList()): List<Int> {
        cc = 0; drops = 0; losses = 0
        val script = ArrayList<Any>()
        script.addAll(unit(5, 1))
        script.addAll(unit(1, 2))
        for (id in buffered) script.addAll(unit(1, id))
        script.add { drops += lost }
        cc = (cc + lost) and 15
        for ((type, id) in following) script.addAll(unit(type, id))
        return receive(script)
    }

    @Test fun noDamagedOrDependentPictureIsReleasedWhateverTheCounterShows() {
        for (lost in listOf(1, 15, 16, 17, 32)) {
            val ids = afterStall(lost, 1 to 3, 5 to 4, 1 to 5, 1 to 6)
            assertEquals("lost $lost", listOf(1, 1, 4, 4, 5, 5), ids)
            assertEquals("lost $lost", 1, losses)
        }
    }

    @Test fun aKeyframeRightAfterTheStallIsUsedNotThrownAway() {
        for (lost in listOf(1, 15, 16, 17, 32)) {
            val ids = afterStall(lost, 5 to 3, 1 to 4, 5 to 5, 1 to 6)
            assertEquals("lost $lost", listOf(1, 1, 3, 3, 4, 4, 5, 5), ids)
            assertEquals("lost $lost", 1, losses)
        }
    }

    /** libsrt first hands over what it had buffered, so the loss can be milliseconds after reading resumes. */
    @Test fun aLossBehindTheBufferedPicturesIsSeenToo() {
        for (lost in listOf(1, 15, 16, 17, 32)) {
            val ids = afterStall(lost, 1 to 5, 5 to 6, 1 to 7, 1 to 8, buffered = listOf(3, 4))
            assertEquals("lost $lost", listOf(1, 1, 2, 2, 3, 3, 6, 6, 7, 7), ids)
            assertEquals("lost $lost", 1, losses)
        }
    }

    /** Seven TS packets per message, as the engine sends: losing 16 messages (112 packets) leaves no counter gap. */
    @Test fun anyNumberOfLostFullSizeMessagesRestartsAtTheNextWholeKeyframe() {
        for (lost in 0..48) {
            cc = 0; drops = 0; losses = 0; reads = 0
            val size = 10
            val units = List(60) { id -> unit(if (id % 10 == 0) 5 else 1, id, size) }
            val messages = units.flatten().chunked(7).map { m -> m.fold(ByteArray(0)) { a, b -> a + b } }
            val first = 5 // packet 35, inside unit 3
            val script = ArrayList<Any>(messages.take(first))
            script.add { drops += lost }
            script.addAll(messages.drop(first + lost))
            val resume = (first + lost) * 7
            val restart = if (lost == 0) 3 else (0 until 60 step 10).first { it * size >= resume }
            val expected = ((0 until 3) + (restart until 59)).flatMap { id -> List(size) { id } } // 59 stays held
            assertEquals("lost $lost messages", expected, receive(script))
            assertEquals("lost $lost messages", lost.coerceAtMost(1), losses)
            assertTrue("one native counter read per picture at most", reads <= units.size)
        }
    }

    /** The link stays poor as reading resumes: the keyframe that ends one recovery is itself cut by the next loss. */
    @Test fun aSecondLossInsideTheRecoveryKeyframeIsANewLoss() {
        for (lost in listOf(1, 15, 16, 17, 32)) {
            cc = 0; drops = 0; losses = 0
            val script = ArrayList<Any>()
            script.addAll(unit(5, 1) + unit(1, 2))
            script.add { drops += 16 }
            cc = (cc + 16) and 15
            script.addAll(unit(5, 3))
            script.add { drops += lost }
            cc = (cc + lost) and 15
            script.addAll(unit(1, 4) + unit(5, 5) + unit(1, 6) + unit(1, 7))
            assertEquals("lost $lost", listOf(1, 1, 5, 5, 6, 6), receive(script))
            assertEquals("lost $lost", 2, losses)
        }
    }

    @Test fun aLossBeforeTheFirstPictureIsNotARecovery() {
        drops = 3
        assertEquals(listOf(1, 1, 2, 2), receive(unit(5, 1) + unit(1, 2) + unit(1, 3)))
        assertEquals(0, losses)
    }

    @Test fun aStallWithoutLossDropsNothing() {
        assertEquals(listOf(1, 1, 2, 2, 3, 3), afterStall(0, 1 to 3, 1 to 4))
        assertEquals(0, losses)
    }
}
