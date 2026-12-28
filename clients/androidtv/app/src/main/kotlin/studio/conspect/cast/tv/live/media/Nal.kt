package studio.conspect.cast.tv.live.media

/**
 * H.264 bitstream helpers for the MoQ legs (#1070). Pure byte handling, no Android types.
 *
 * Engine output (play): `avc1`, 4-byte length-prefixed NAL units, SPS/PPS only in the avcC record.
 * App output (publish): `avc3`, Annex-B, SPS/PPS repeated in front of every IDR access unit.
 */
internal object Nal {
    const val NON_IDR = 1
    const val IDR = 5
    const val SEI = 6
    const val SPS = 7
    const val PPS = 8
    const val AUD = 9

    private val START = byteArrayOf(0, 0, 0, 1)

    fun type(header: Byte): Int = header.toInt() and 0x1f

    /** NAL unit payloads (without start codes) of an Annex-B buffer. Accepts 3- and 4-byte start codes. */
    fun splitAnnexB(data: ByteArray, offset: Int = 0, length: Int = data.size - offset): List<ByteArray> {
        val end = offset + length
        require(offset >= 0 && length >= 0 && end <= data.size)
        val starts = ArrayList<Int>()
        var i = offset
        while (i + 3 <= end) {
            if (data[i].toInt() == 0 && data[i + 1].toInt() == 0 && data[i + 2].toInt() == 1) {
                starts += i + 3
                i += 3
            } else i++
        }
        val out = ArrayList<ByteArray>(starts.size)
        for ((n, s) in starts.withIndex()) {
            var e = if (n + 1 < starts.size) starts[n + 1] - 3 else end
            // Trailing zero bytes belong to the next 4-byte start code (or are trailing_zero_8bits).
            while (e > s && data[e - 1].toInt() == 0) e--
            if (e > s) out += data.copyOfRange(s, e)
        }
        return out
    }

    /** NAL units of a 4-byte length-prefixed (AVCC) access unit. Throws on a truncated or oversized length. */
    fun splitLengthPrefixed(data: ByteArray, prefix: Int = 4): List<ByteArray> {
        require(prefix in 1..4)
        val out = ArrayList<ByteArray>()
        var i = 0
        while (i < data.size) {
            require(i + prefix <= data.size) { "truncated NAL length" }
            var len = 0L
            repeat(prefix) { k -> len = (len shl 8) or (data[i + k].toLong() and 0xff) }
            i += prefix
            require(len > 0 && i + len <= data.size) { "NAL length out of range" }
            out += data.copyOfRange(i, i + len.toInt())
            i += len.toInt()
        }
        return out
    }

    fun joinAnnexB(nals: List<ByteArray>): ByteArray {
        val out = ByteArray(nals.sumOf { it.size + START.size })
        var i = 0
        for (n in nals) {
            START.copyInto(out, i); i += START.size
            n.copyInto(out, i); i += n.size
        }
        return out
    }

    /** Length-prefixed AU to Annex-B, as MediaCodec wants it. */
    fun avccToAnnexB(data: ByteArray, prefix: Int = 4): ByteArray = joinAnnexB(splitLengthPrefixed(data, prefix))

    fun isKeyframeAnnexB(data: ByteArray, offset: Int = 0, length: Int = data.size - offset): Boolean =
        splitAnnexB(data, offset, length).any { type(it[0]) == IDR }
}

/** The parts of an `AVCDecoderConfigurationRecord` (ISO/IEC 14496-15 5.3.3.1) the decoder needs. */
internal class AvcConfig(val profile: Int, val compat: Int, val level: Int, val lengthSize: Int,
    val sps: List<ByteArray>, val pps: List<ByteArray>) {

    /** `csd-0` / `csd-1` for MediaCodec, each with a 4-byte start code. */
    val csd0: ByteArray get() = Nal.joinAnnexB(sps)
    val csd1: ByteArray get() = Nal.joinAnnexB(pps)
    val codec: String get() = "avc1.%02x%02x%02x".format(profile, compat, level)

    companion object {
        fun parse(record: ByteArray): AvcConfig {
            require(record.size >= 7 && record[0].toInt() == 1) { "not an avcC record" }
            val lengthSize = (record[4].toInt() and 0x03) + 1
            var i = 5
            fun u8(): Int { require(i < record.size) { "truncated avcC" }; return record[i++].toInt() and 0xff }
            fun unit(): ByteArray {
                val len = (u8() shl 8) or u8()
                require(len > 0 && i + len <= record.size) { "truncated avcC unit" }
                return record.copyOfRange(i, i + len).also { i += len }
            }
            val sps = List(u8() and 0x1f) { unit() }
            val pps = List(u8()) { unit() }
            require(sps.isNotEmpty() && pps.isNotEmpty()) { "avcC without SPS/PPS" }
            require(sps.all { Nal.type(it[0]) == Nal.SPS } && pps.all { Nal.type(it[0]) == Nal.PPS })
            return AvcConfig(record[1].toInt() and 0xff, record[2].toInt() and 0xff, record[3].toInt() and 0xff,
                lengthSize, sps, pps)
        }

        /** Hex text from a catalog `description` (the engine writes hex, moq-ffi hands raw bytes). */
        fun hex(text: String): ByteArray {
            val s = text.trim()
            require(s.length % 2 == 0 && s.all { it in '0'..'9' || it in 'a'..'f' || it in 'A'..'F' }) { "bad hex" }
            return ByteArray(s.length / 2) { s.substring(it * 2, it * 2 + 2).toInt(16).toByte() }
        }
    }
}

/**
 * Publisher side: turns MediaCodec output buffers into the access units the engine ingest accepts.
 * Codec-config buffers are remembered (never sent alone); every IDR AU gets SPS/PPS in front unless it already
 * carries them. Output always uses 4-byte start codes.
 */
internal class AnnexBPacketizer {
    private var sps: List<ByteArray> = emptyList()
    private var pps: List<ByteArray> = emptyList()
    val hasConfig: Boolean get() = sps.isNotEmpty() && pps.isNotEmpty()
    private var description: ByteArray? = null

    private fun sets(newSps: List<ByteArray>, newPps: List<ByteArray>) {
        if (newSps.isNotEmpty()) sps = newSps
        if (newPps.isNotEmpty()) pps = newPps
        // AVC1 below describes one SPS/PPS pair. Do not offer it for an ambiguous stream.
        val next = if (sps.size == 1 && pps.size == 1 && sps.single().size in 4..65535 && pps.single().size <= 65535)
            Avc1.avcC(sps.single(), pps.single()) else null
        if (next == null || description?.contentEquals(next) != true) description = next
    }

    /** Feed a `BUFFER_FLAG_CODEC_CONFIG` buffer (or csd-0 + csd-1 concatenated). */
    fun config(data: ByteArray) {
        val nals = Nal.splitAnnexB(data)
        sets(nals.filter { Nal.type(it[0]) == Nal.SPS }, nals.filter { Nal.type(it[0]) == Nal.PPS })
    }

    class Unit(val payload: ByteArray, val keyframe: Boolean)

    /**
     * One encoded frame. Returns null when it cannot be sent: before the first IDR, or for an IDR without
     * any known parameter sets. Any SPS/PPS inside the frame also update the remembered config.
     */
    fun frame(data: ByteArray, offset: Int = 0, length: Int = data.size - offset): Unit? {
        val nals = Nal.splitAnnexB(data, offset, length).filter { Nal.type(it[0]) != Nal.AUD }
        if (nals.isEmpty()) return null
        val inlineSps = nals.filter { Nal.type(it[0]) == Nal.SPS }
        val inlinePps = nals.filter { Nal.type(it[0]) == Nal.PPS }
        if (inlineSps.isNotEmpty() || inlinePps.isNotEmpty()) sets(inlineSps, inlinePps)
        val key = nals.any { Nal.type(it[0]) == Nal.IDR }
        if (key) {
            if (!hasConfig) return null
            val body = nals.filter { val t = Nal.type(it[0]); t != Nal.SPS && t != Nal.PPS }
            return Unit(Nal.joinAnnexB(sps + pps + body), true)
        }
        if (!started) return null
        return Unit(Nal.joinAnnexB(nals), false)
    }

    /** Cached avcC for one representable pair, or null. Treat the returned array as immutable. */
    fun avcC(): ByteArray? = description

    private var started = false
    /** Call after a keyframe [Unit] was actually written. */
    fun sent(unit: Unit) { if (unit.keyframe) started = true }
    /** After a discontinuity (encoder reset, resolution change) wait for the next IDR again. */
    fun reset() { started = false }
}

/** An AVC1 frame and its catalog use the same encoder dimensions and parameter sets. */
internal class Avc1Config(val width: Int, val height: Int, val avcC: ByteArray) {
    fun matches(other: Avc1Config?): Boolean = this === other ||
        (other != null && width == other.width && height == other.height && avcC.contentEquals(other.avcC))
}

/** One producer's AVC1 catalog is immutable. After any mismatch, wait for a matching IDR again. */
internal class Avc1Gate(val catalog: Avc1Config) {
    enum class Frame { KEY, DELTA, WAIT_KEY, INCOMPATIBLE }
    private var keyNeeded = true

    fun frame(config: Avc1Config?, key: Boolean): Frame {
        if (!catalog.matches(config)) {
            keyNeeded = true
            return Frame.INCOMPATIBLE
        }
        if (keyNeeded) {
            if (!key) return Frame.WAIT_KEY
            keyNeeded = false
            return Frame.KEY
        }
        return Frame.DELTA
    }
}

/**
 * AVC1 packaging (length-prefixed NAL units with an out-of-band avcC), the alternative format offered once when ingest
 * refuses our AVC3 (Annex-B inline) catalog as unsupported (lead, #1070). Pure.
 */
internal object Avc1 {
    /** AVCDecoderConfigurationRecord (ISO/IEC 14496-15 5.3.3.1), 4-byte lengths, one SPS and one PPS. */
    fun avcC(sps: ByteArray, pps: ByteArray): ByteArray {
        require(sps.size >= 4 && pps.isNotEmpty())
        val out = java.io.ByteArrayOutputStream()
        out.write(1); out.write(sps[1].toInt()); out.write(sps[2].toInt()); out.write(sps[3].toInt())
        out.write(0xff); out.write(0xe1); out.write(sps.size shr 8); out.write(sps.size and 0xff); out.write(sps)
        out.write(1); out.write(pps.size shr 8); out.write(pps.size and 0xff); out.write(pps)
        return out.toByteArray()
    }

    /** One Annex-B access unit as 4-byte length-prefixed NAL units, parameter sets left out (they are in the avcC). */
    fun frame(annexB: ByteArray): ByteArray {
        val nals = Nal.splitAnnexB(annexB).filter { val t = Nal.type(it[0]); t != Nal.SPS && t != Nal.PPS && t != Nal.AUD }
        val out = ByteArray(nals.sumOf { it.size + 4 })
        var i = 0
        for (n in nals) {
            out[i] = (n.size ushr 24).toByte(); out[i + 1] = (n.size ushr 16).toByte()
            out[i + 2] = (n.size ushr 8).toByte(); out[i + 3] = n.size.toByte(); i += 4
            n.copyInto(out, i); i += n.size
        }
        return out
    }
}
