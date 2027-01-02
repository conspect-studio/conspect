package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class NalTest {
    private val sps = byteArrayOf(0x67, 0x42, 0xc0.toByte(), 0x1f, 0x11)
    private val pps = byteArrayOf(0x68, 0xce.toByte(), 0x3c, 0x80.toByte())
    private val idr = byteArrayOf(0x65, 0x88.toByte(), 0x84.toByte(), 0x00, 0x21)
    private val slice = byteArrayOf(0x41, 0x9a.toByte(), 0x00, 0x01)
    private val aud = byteArrayOf(0x09, 0x10)

    private fun bytes(vararg parts: ByteArray) = parts.fold(ByteArray(0)) { a, b -> a + b }
    private val sc4 = byteArrayOf(0, 0, 0, 1)
    private val sc3 = byteArrayOf(0, 0, 1)
    private fun len(n: ByteArray) = byteArrayOf(0, 0, (n.size shr 8).toByte(), n.size.toByte()) + n

    @Test fun splitsMixedStartCodesAndKeepsInternalZeros() {
        val data = bytes(sc4, sps, sc3, pps, sc4, idr)
        val nals = Nal.splitAnnexB(data)
        assertEquals(3, nals.size)
        assertArrayEquals(sps, nals[0]); assertArrayEquals(pps, nals[1])
        // idr ends with 0x21 after an internal 0x00: must be kept intact.
        assertArrayEquals(idr, nals[2])
    }

    @Test fun lengthPrefixedRoundTripToAnnexB() {
        val au = bytes(len(idr), len(slice))
        assertArrayEquals(bytes(sc4, idr, sc4, slice), Nal.avccToAnnexB(au))
    }

    @Test fun truncatedOrZeroLengthIsRejected() {
        assertThrows(IllegalArgumentException::class.java) { Nal.splitLengthPrefixed(byteArrayOf(0, 0, 0, 9, 0x65)) }
        assertThrows(IllegalArgumentException::class.java) { Nal.splitLengthPrefixed(byteArrayOf(0, 0, 0, 0)) }
        assertThrows(IllegalArgumentException::class.java) { Nal.splitLengthPrefixed(byteArrayOf(0, 0)) }
    }

    @Test fun parsesAvcCRecordIntoCsd() {
        val record = bytes(byteArrayOf(1, 0x42, 0xc0.toByte(), 0x1f, 0xff.toByte(), 0xe1.toByte(), 0, sps.size.toByte()), sps,
            byteArrayOf(1, 0, pps.size.toByte()), pps)
        val c = AvcConfig.parse(record)
        assertEquals(4, c.lengthSize)
        assertEquals("avc1.42c01f", c.codec)
        assertArrayEquals(bytes(sc4, sps), c.csd0)
        assertArrayEquals(bytes(sc4, pps), c.csd1)
        assertArrayEquals(record, AvcConfig.hex(record.joinToString("") { "%02x".format(it) }))
    }

    @Test fun malformedAvcCIsRejected() {
        assertThrows(IllegalArgumentException::class.java) { AvcConfig.parse(byteArrayOf(1, 2, 3)) }
        assertThrows(IllegalArgumentException::class.java) {
            AvcConfig.parse(byteArrayOf(1, 0x42, 0, 0x1f, 0xff.toByte(), 0xe1.toByte(), 0, 40, 0x67))
        }
        assertThrows(IllegalArgumentException::class.java) { AvcConfig.hex("abc") }
        assertThrows(IllegalArgumentException::class.java) { AvcConfig.hex("zz") }
    }

    @Test fun packetizerPrependsParameterSetsToEveryIdrAndDropsAud() {
        val p = AnnexBPacketizer()
        assertNull("no IDR without config", p.frame(bytes(sc4, idr)))
        p.config(bytes(sc4, sps, sc4, pps))
        assertNull("deltas before the first IDR are not sendable", p.frame(bytes(sc4, slice)))
        val key = checkNotNull(p.frame(bytes(sc4, aud, sc4, idr)))
        assertTrue(key.keyframe)
        assertArrayEquals(bytes(sc4, sps, sc4, pps, sc4, idr), key.payload)
        p.sent(key)
        val delta = checkNotNull(p.frame(bytes(sc3, slice)))
        assertFalse(delta.keyframe)
        assertArrayEquals(bytes(sc4, slice), delta.payload)
        // Second IDR also gets SPS/PPS, without duplicating inline ones.
        val again = checkNotNull(p.frame(bytes(sc4, sps, sc4, pps, sc4, idr)))
        assertArrayEquals(bytes(sc4, sps, sc4, pps, sc4, idr), again.payload)
    }

    @Test fun packetizerResetWaitsForNextIdr() {
        val p = AnnexBPacketizer()
        p.config(bytes(sc4, sps, sc4, pps))
        p.sent(checkNotNull(p.frame(bytes(sc4, idr))))
        p.reset()
        assertNull(p.frame(bytes(sc4, slice)))
        assertTrue(Nal.isKeyframeAnnexB(bytes(sc4, idr)))
        assertFalse(Nal.isKeyframeAnnexB(bytes(sc4, slice)))
    }
}
