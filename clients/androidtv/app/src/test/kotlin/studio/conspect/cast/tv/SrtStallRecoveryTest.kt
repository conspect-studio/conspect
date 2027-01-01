package studio.conspect.cast.tv

import io.github.thibaultbee.srtdroid.core.models.SrtSocket
import org.junit.Assert.assertEquals
import org.junit.Test
import java.io.ByteArrayOutputStream
import java.io.IOException

/**
 * The player stops reading, libsrt discards, then reading resumes (#834). Pure JVM: a scripted link stands for the
 * socket, so this does not prove the native call, libsrt's own buffer or the player's restart.
 */
class SrtStallRecoveryTest {
    private val stream = TsMessages()
    private var losses = 0

    /** Delivers every message of [stream] but the ones [lost], numbered from [firstSeq]. */
    private fun receive(lost: Set<Int>, firstSeq: Int = 100, known: Boolean = true): ByteArray {
        losses = 0
        val left = ArrayDeque(stream.messages.indices.filter { it !in lost })
        var sequence = SrtLossGuard.UNKNOWN
        val link = object : SrtLink {
            override fun recv(buf: ByteArray): Int {
                val i = left.removeFirstOrNull() ?: throw IOException("end")
                if (known) sequence = (firstSeq + i) and 0x7fffffff
                return stream.messages[i].also { it.copyInto(buf) }.size
            }
            override fun close() = Unit
        }
        val reader = SrtReader(link, SrtLossGuard({ sequence }, { losses += 1 })::process)
        val out = ByteArrayOutputStream()
        val buf = ByteArray(500) // the player's reads do not follow messages
        try {
            while (true) out.write(buf, 0, reader.read(buf, 0, buf.size))
        } catch (end: IOException) {
            return out.toByteArray()
        }
    }

    /** Every position and 1 to 40 messages, so every TS counter value, including the 16 that show no gap. */
    @Test fun noDamagedOrDependentPictureIsReleasedWhereverTheLossIs() {
        for (count in 1..40) for (first in 1 until stream.messages.size - count) {
            val out = receive((first until first + count).toSet())
            assertEquals("lost $count at $first", null, stream.problem(out))
            assertEquals("lost $count at $first", 1, losses)
        }
    }

    /**
     * Recovery is no later than it must be: the first whole IDR is the next picture released. The picture held when
     * the loss comes is given up even if it happened to be whole: nothing in the stream says so.
     */
    @Test fun theFirstWholeKeyframeAfterTheLossIsUsed() {
        for (count in listOf(1, 16, 17)) for (first in 1 until stream.messages.size - count) {
            val lost = (first until first + count).toSet()
            val whole = stream.wholePictures(lost)
            val held = (first - 1 downTo 0).firstNotNullOf { stream.released(stream.messages[it]).keys.lastOrNull() }
            val restart = whole.firstOrNull { it > held && it % TsMessages.GOP == 0 } ?: TsMessages.PICTURES
            val expected = (0 until held) + (restart until TsMessages.PICTURES - 1) // the last one stays held
            assertEquals("lost $count at $first", expected.filter { it < TsMessages.PICTURES - 1 },
                stream.released(receive(lost)).keys.toList())
        }
    }

    @Test fun twoSeparateLossesAreTwoEvenInsideTheRecoveryKeyframe() {
        val keyframe = stream.messages.indexOfFirst { m -> m.toList().chunked(188).any { it[20].toInt() == 10 && it[21].toInt() == 3 } }
        val out = receive(setOf(5) + (keyframe until keyframe + 16))
        assertEquals(null, stream.problem(out))
        assertEquals(2, losses)
    }

    @Test fun theSequenceWrapIsNotALoss() {
        val out = receive(emptySet(), firstSeq = 0x7fffffff - 5)
        assertEquals((0 until TsMessages.PICTURES - 1).toList(), stream.released(out).keys.toList())
        assertEquals(0, losses)
    }

    /** Without sequences the TS counter still finds the losses it can show, as before. */
    @Test fun anUnknownSequenceFallsBackToTheCounter() {
        assertEquals((0 until TsMessages.PICTURES - 1).toList(), stream.released(receive(emptySet(), known = false)).keys.toList())
        assertEquals(0, losses)
        assertEquals(null, stream.problem(receive(setOf(30), known = false)))
        assertEquals(1, losses)
    }

    /** srtdroid keeps its handle private: an upgrade that renames it must fail here, not fall back in silence. */
    @Test fun srtdroidStillKeepsTheSocketHandleWhereItIsRead() {
        assertEquals(Int::class.javaPrimitiveType, SrtSocket::class.java.getDeclaredField(SrtMessages.SOCKET_FIELD).type)
    }
}
