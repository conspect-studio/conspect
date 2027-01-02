package studio.conspect.cast.tv.iso.store

import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.nio.ByteBuffer

/**
 * A durable ISO file (#1070, lead): fragmented MP4 written forward only, so an abrupt end loses at most the open
 * fragment plus whatever the storage had not yet made durable.
 *
 * Layout: `ftyp` (iso6, compatible isom/mp41/dash) and `moov` (mvhd, one trak per track, mvex/trex) once; then per
 * fragment `moof` (mfhd, one traf per track: tfhd with default-base-is-moof, tfdt with the 64-bit decode time, trun
 * with a moof-relative data offset and per-sample duration, size and flags) + `mdat`. File positions are Long, so there
 * is no 4 GB ceiling on any Android version (MediaMuxer had one before Android 11).
 *
 * Samples arrive as encoder output: AVC/HEVC in length-prefixed (AVCC/HVCC) form with the codec configuration record
 * given up front, AAC as raw access units with its AudioSpecificConfig. After [fragmentUs], audio can cut a fragment
 * without a video keyframe. Decode from a sync sample, not an arbitrary fragment boundary. [flushFragment] writes and fsyncs; callers run it off
 * the encoder thread. Not thread safe: one writer thread.
 *
 * At a clean [close] the file is complete as it stands (fragmented MP4 needs no index rewrite). After an abrupt end,
 * [IsoFragments.truncateToFragments] cuts the torn tail.
 */
internal class FragmentedIsoWriter(
    private val file: File,
    private val tracks: List<TrackSpec>,
    private val fragmentUs: Long = 1_000_000,
    /** Wall-clock capture start (ms since epoch), on the same clock as the live session, stored in the file (udta). */
    private val captureStartUnixMs: Long,
    private val sync: (FileOutputStream) -> Unit = { it.fd.sync() },
    /** mdat payloads above this use the 64-bit size form (tests lower it to exercise that path without 4 GB). */
    private val largeMdatAbove: Long = 0xffffffffL - 16,
) {
    sealed class Codec {
        /** AVC: avcC record (AVCDecoderConfigurationRecord). */
        class Avc(val avcC: ByteArray) : Codec()
        /** HEVC: hvcC record (HEVCDecoderConfigurationRecord). */
        class Hevc(val hvcC: ByteArray) : Codec()
        /** AAC-LC: AudioSpecificConfig. */
        class Aac(val asc: ByteArray, val sampleRate: Int, val channels: Int, val bitrate: Int) : Codec()
    }

    class TrackSpec(val codec: Codec, val timescale: Int, val width: Int = 0, val height: Int = 0, val rotation: Int = 0)

    private class Sample(val data: ByteArray, val ptsUs: Long, val key: Boolean)
    private class Pending { val samples = ArrayList<Sample>(); var lastDurationTicks = 0L }

    private val out = FileOutputStream(file)
    private var position = 0L
    private var sequence = 0
    private val pending = tracks.map { Pending() }
    private var startUs = Long.MIN_VALUE
    private var openSinceUs = Long.MIN_VALUE
    private val video = tracks.indexOfFirst { it.codec !is Codec.Aac }
    // Allow jitter at 2 fps; beyond two nominal periods leave a timeline gap.
    private val maxPictureUs = 1_000_000L
    var fragments = 0
        private set
    var bytes = 0L
        private set
    /** Samples refused because they went backwards in time on their track (counted, never written). */
    var regressions = 0
        private set
    var pictureGap = false
        private set
    private var closed = false

    init {
        require(tracks.isNotEmpty() && tracks.count { it.codec !is Codec.Aac } <= 1)
        writeRaw(ftyp())
        writeRaw(moov())
        out.flush(); sync(out)
    }

    private val lastWrittenUs = LongArray(tracks.size) { Long.MIN_VALUE }
    /**
     * Audio that arrived before the first video keyframe (run 51890651300: sound began 392 / 585 ms after the
     * picture). The mic reaches the writer sooner than the camera's picture does through its encoder, so audio
     * captured after the keyframe can arrive first; it is kept here and written from the keyframe's time on.
     */
    private val beforeStart = ArrayDeque<Triple<Int, ByteArray, Long>>()
    private val beforeStartMax = 512

    /**
     * One encoded sample of [track], on the writer thread. Either track can force a durable cut when the
     * keyframe is late. Returns false when the
     * sample is refused: before the first video keyframe, or not after the track's previous sample.
     */
    fun add(track: Int, data: ByteArray, ptsUs: Long, key: Boolean): Boolean {
        check(!closed)
        val p = pending[track]
        val last = p.samples.lastOrNull()?.ptsUs ?: lastWrittenUs[track]
        if (last != Long.MIN_VALUE && ptsUs <= last) { regressions++; return false }
        if (startUs == Long.MIN_VALUE) {
            // Time zero is the first video keyframe (or the first sample of an audio-only take).
            if (video >= 0 && track != video) {
                if (beforeStart.size >= beforeStartMax) beforeStart.removeFirst()
                beforeStart.addLast(Triple(track, data, ptsUs))
                return true
            }
            if (video >= 0 && !key) return false
            startUs = ptsUs
            if (openSinceUs == Long.MIN_VALUE) openSinceUs = ptsUs
            p.samples += Sample(data, ptsUs, key)
            // Kept audio from the keyframe's time on (earlier audio has no picture to go with).
            for ((t, d, us) in beforeStart) if (us >= startUs) {
                val q = pending[t]; val l = q.samples.lastOrNull()?.ptsUs ?: Long.MIN_VALUE
                if (us > l) q.samples += Sample(d, us, true)
            }
            beforeStart.clear()
            return true
        }
        if (ptsUs < startUs) { regressions++; return false }
        if (openSinceUs == Long.MIN_VALUE) openSinceUs = ptsUs
        // Prefer a sync point, but bound the uncommitted tail even without a camera.
        // A fragment is not a decoder reset: dependent frames retain their earlier
        // references in the file and their non-sync sample flags in the next trun.
        val elapsed = ptsUs - openSinceUs
        // A trun has no per-sample start time. Resume after an outage in a new tfdt,
        // even when the most recent audio-only cut was less than fragmentUs ago.
        val resume = track == video && last != Long.MIN_VALUE && ptsUs - last > maxPictureUs
        if (resume) pictureGap = true
        val cut = resume || (elapsed >= fragmentUs && (track != video || key ||
            elapsed - fragmentUs >= minOf(fragmentUs / 2, 500_000L)))
        if (cut) {
            writeFragment(nextUs = { t -> if (t == track) ptsUs else null })
            openSinceUs = ptsUs
        }
        p.samples += Sample(data, ptsUs, key)
        return true
    }

    /** Clean end: the last fragment, fsynced. The file is complete. */
    fun close() {
        if (closed) return
        closed = true
        try { writeFragment(nextUs = { null }) } finally { out.close() }
        // The real span into mvhd/tkhd/mdhd/mehd: Android's MediaExtractor gives no duration without it.
        IsoFragments.patchDurations(file)
    }

    /** Abandon (disk full, fault): what is already fsynced stays; the open fragment is dropped. */
    fun abandon() {
        if (closed) return
        closed = true
        runCatching { out.close() }
    }

    private fun writeFragment(nextUs: (Int) -> Long?) {
        val trafs = ArrayList<Pair<Int, List<Pair<Sample, Long>>>>() // track -> (sample, duration ticks)
        for ((i, p) in pending.withIndex()) {
            if (p.samples.isEmpty()) continue
            val ts = tracks[i].timescale
            val nextPts = nextUs(i)
            // An audio-triggered cut does not tell us the next picture's PTS. Keep one
            // unresolved picture until its successor arrives, even across audio-only cuts.
            val count = if (i == video && nextPts == null && !closed) p.samples.size - 1 else p.samples.size
            if (count == 0) continue
            val list = List(count) { k ->
                val s = p.samples[k]
                val nextUs = if (k + 1 < p.samples.size) p.samples[k + 1].ptsUs else nextPts
                val d = when {
                    i == video && nextUs != null && nextUs - s.ptsUs > maxPictureUs ->
                        p.lastDurationTicks.takeIf { it > 0 } ?: defaultDuration(i)
                    nextUs != null -> ticks(nextUs - startUs, ts) - ticks(s.ptsUs - startUs, ts)
                    i == video -> p.lastDurationTicks.takeIf { it > 0 } ?: defaultDuration(i)
                    else -> defaultDuration(i)
                }
                if (i == video && nextUs != null && nextUs - s.ptsUs <= maxPictureUs) p.lastDurationTicks = maxOf(1L, d)
                s to maxOf(1L, d)
            }
            trafs += i to list
        }
        if (trafs.isEmpty()) return
        sequence++
        // moof first (needs its own size for the data offsets), then mdat.
        val mdatPayload = trafs.sumOf { (_, l) -> l.sumOf { it.first.data.size.toLong() } }
        val mdatHeader = if (mdatPayload > largeMdatAbove) 16 else 8
        var moof = moof(trafs, dataStart = 0)
        moof = moof(trafs, dataStart = moof.size + mdatHeader)
        val moofStart = position
        writeRaw(moof)
        val head = ByteArrayOutputStream(16)
        DataOutputStream(head).apply {
            if (mdatHeader == 16) { writeInt(1); writeInt(MDAT); writeLong(mdatPayload + 16) }
            else { writeInt((mdatPayload + 8).toInt()); writeInt(MDAT) }
        }
        writeRaw(head.toByteArray())
        for ((i, l) in trafs) {
            for ((s, _) in l) writeRaw(s.data)
            lastWrittenUs[i] = l.last().first.ptsUs
            pending[i].samples.subList(0, l.size).clear()
        }
        check(position > moofStart)
        out.flush()
        sync(out)
        fragments++
    }

    private fun defaultDuration(track: Int): Long = when (val c = tracks[track].codec) {
        is Codec.Aac -> 1024L * tracks[track].timescale / c.sampleRate
        else -> tracks[track].timescale / 30L
    }

    private fun ticks(us: Long, timescale: Int): Long = Math.floorDiv(us * timescale, 1_000_000L)

    private fun writeRaw(b: ByteArray) {
        try {
            out.write(b)
        } catch (e: IOException) {
            throw e
        }
        position += b.size
        bytes = position
    }

    // ---- boxes ----

    private fun box(type: Int, body: DataOutputStream.() -> Unit): ByteArray {
        val content = ByteArrayOutputStream()
        DataOutputStream(content).body()
        val c = content.toByteArray()
        val o = ByteArrayOutputStream(c.size + 8)
        DataOutputStream(o).apply { writeInt(c.size + 8); writeInt(type); write(c) }
        return o.toByteArray()
    }

    private fun full(type: Int, version: Int, flags: Int, body: DataOutputStream.() -> Unit) =
        box(type) { writeInt((version shl 24) or flags); body() }

    private fun ftyp() = box(FTYP) {
        writeInt(fourcc("iso6")); writeInt(0)
        for (b in listOf("iso6", "isom", "mp41", "dash", "avc1")) writeInt(fourcc(b))
    }

    private fun moov() = box(MOOV) {
        write(full(fourcc("mvhd"), 0, 0) {
            writeInt(0); writeInt(0); writeInt(MOVIE_TIMESCALE); writeInt(0) // times, timescale, duration unknown
            writeInt(0x00010000); writeShort(0x0100); writeShort(0); writeInt(0); writeInt(0)
            matrix(0)
            repeat(6) { writeInt(0) }
            writeInt(tracks.size + 1)
        })
        tracks.forEachIndexed { i, t -> write(trak(i + 1, t)) }
        write(box(fourcc("mvex")) {
            // mehd: the whole span, patched in place at close / recovery (IsoFragments.patchDurations).
            write(full(fourcc("mehd"), 1, 0) { writeLong(0) })
            tracks.indices.forEach { i ->
            write(full(fourcc("trex"), 0, 0) { writeInt(i + 1); writeInt(1); writeInt(0); writeInt(0); writeInt(0) })
        } })
        // Capture start on the session clock: lines the ISO up with the live recording at the studio.
        write(box(fourcc("udta")) {
            write(box(fourcc("cspt")) { writeLong(captureStartUnixMs) })
        })
    }

    private fun DataOutputStream.matrix(rotation: Int) {
        val (a, b, c, d) = when (((rotation % 360) + 360) % 360) {
            90 -> listOf(0, 0x10000, -0x10000, 0)
            180 -> listOf(-0x10000, 0, 0, -0x10000)
            270 -> listOf(0, -0x10000, 0x10000, 0)
            else -> listOf(0x10000, 0, 0, 0x10000)
        }
        writeInt(a); writeInt(b); writeInt(0); writeInt(c); writeInt(d); writeInt(0); writeInt(0); writeInt(0); writeInt(0x40000000)
    }

    private fun trak(id: Int, t: TrackSpec): ByteArray {
        val audio = t.codec is Codec.Aac
        return box(fourcc("trak")) {
            write(full(fourcc("tkhd"), 0, 3) {
                writeInt(0); writeInt(0); writeInt(id); writeInt(0); writeInt(0)
                writeInt(0); writeInt(0); writeShort(0); writeShort(0)
                writeShort(if (audio) 0x0100 else 0); writeShort(0)
                matrix(if (audio) 0 else t.rotation)
                writeInt(t.width shl 16); writeInt(t.height shl 16)
            })
            write(box(fourcc("mdia")) {
                write(full(fourcc("mdhd"), 0, 0) {
                    writeInt(0); writeInt(0); writeInt(t.timescale); writeInt(0); writeShort(0x55c4); writeShort(0)
                })
                write(full(fourcc("hdlr"), 0, 0) {
                    writeInt(0); writeInt(fourcc(if (audio) "soun" else "vide")); writeInt(0); writeInt(0); writeInt(0)
                    write((if (audio) "SoundHandler" else "VideoHandler").toByteArray()); writeByte(0)
                })
                write(box(fourcc("minf")) {
                    write(if (audio) full(fourcc("smhd"), 0, 0) { writeInt(0) }
                        else full(fourcc("vmhd"), 0, 1) { writeShort(0); writeShort(0); writeShort(0); writeShort(0) })
                    write(box(fourcc("dinf")) {
                        write(full(fourcc("dref"), 0, 0) { writeInt(1); write(full(fourcc("url "), 0, 1) {}) })
                    })
                    write(box(fourcc("stbl")) {
                        write(full(fourcc("stsd"), 0, 0) { writeInt(1); write(sampleEntry(t)) })
                        write(full(fourcc("stts"), 0, 0) { writeInt(0) })
                        write(full(fourcc("stsc"), 0, 0) { writeInt(0) })
                        write(full(fourcc("stsz"), 0, 0) { writeInt(0); writeInt(0) })
                        write(full(fourcc("stco"), 0, 0) { writeInt(0) })
                    })
                })
            })
        }
    }

    private fun sampleEntry(t: TrackSpec): ByteArray = when (val c = t.codec) {
        is Codec.Aac -> box(fourcc("mp4a")) {
            repeat(6) { writeByte(0) }; writeShort(1)
            writeInt(0); writeInt(0); writeShort(c.channels); writeShort(16); writeShort(0); writeShort(0)
            writeInt(c.sampleRate shl 16)
            write(full(fourcc("esds"), 0, 0) { write(esDescriptor(c)) })
        }
        is Codec.Avc -> visual("avc1", t) { write(box(fourcc("avcC")) { write(c.avcC) }) }
        is Codec.Hevc -> visual("hvc1", t) { write(box(fourcc("hvcC")) { write(c.hvcC) }) }
    }

    private fun visual(type: String, t: TrackSpec, config: DataOutputStream.() -> Unit) = box(fourcc(type)) {
        repeat(6) { writeByte(0) }; writeShort(1)
        writeShort(0); writeShort(0); repeat(3) { writeInt(0) }
        writeShort(t.width); writeShort(t.height)
        writeInt(0x00480000); writeInt(0x00480000); writeInt(0); writeShort(1)
        repeat(32) { writeByte(0) }
        writeShort(0x18); writeShort(-1)
        config()
    }

    private fun esDescriptor(c: Codec.Aac): ByteArray {
        fun desc(tag: Int, body: ByteArray): ByteArray {
            val o = ByteArrayOutputStream()
            o.write(tag)
            // Four-byte length form: what most muxers write.
            val n = body.size
            o.write(0x80 or ((n shr 21) and 0x7f)); o.write(0x80 or ((n shr 14) and 0x7f)); o.write(0x80 or ((n shr 7) and 0x7f)); o.write(n and 0x7f)
            o.write(body)
            return o.toByteArray()
        }
        val dsi = desc(0x05, c.asc)
        val dcd = ByteArrayOutputStream().apply {
            DataOutputStream(this).apply {
                writeByte(0x40) // AAC
                writeByte(0x15) // audio stream
                writeByte(0); writeShort(0) // buffer size
                writeInt(c.bitrate); writeInt(c.bitrate)
                write(dsi)
            }
        }.toByteArray()
        val es = ByteArrayOutputStream().apply {
            DataOutputStream(this).apply { writeShort(1); writeByte(0); write(desc(0x04, dcd)); write(desc(0x06, byteArrayOf(2))) }
        }.toByteArray()
        return desc(0x03, es)
    }

    private fun moof(trafs: List<Pair<Int, List<Pair<Sample, Long>>>>, dataStart: Int): ByteArray {
        var dataOffset = dataStart
        return box(MOOF) {
            write(full(fourcc("mfhd"), 0, 0) { writeInt(sequence) })
            for ((i, l) in trafs) {
                val audio = tracks[i].codec is Codec.Aac
                write(box(fourcc("traf")) {
                    // default-base-is-moof: data offsets are relative to this moof (no absolute 32-bit offsets).
                    write(full(fourcc("tfhd"), 0, 0x020000) { writeInt(i + 1) })
                    // Decode time from the first sample's own stamp, so a real gap stays a gap and A/V stay aligned.
                    write(full(fourcc("tfdt"), 1, 0) { writeLong(ticks(l.first().first.ptsUs - startUs, tracks[i].timescale)) })
                    write(full(fourcc("trun"), 0, 0x000001 or 0x000100 or 0x000200 or 0x000400) {
                        writeInt(l.size); writeInt(dataOffset)
                        for ((s, d) in l) {
                            writeInt(d.toInt()); writeInt(s.data.size)
                            writeInt(if (audio || s.key) 0x02000000 else 0x01010000)
                        }
                    })
                })
                dataOffset += l.sumOf { it.first.data.size }
            }
        }
    }

    companion object {
        /** A const: moov() runs from init, before later property initialisers (run 1: timescale 0 in mvhd). */
        private const val MOVIE_TIMESCALE = 1000
        const val MDAT = 0x6d646174
        const val MOOF = 0x6d6f6f66
        const val MOOV = 0x6d6f6f76
        const val FTYP = 0x66747970
        fun fourcc(s: String): Int = s.toByteArray(Charsets.US_ASCII).fold(0) { a, b -> (a shl 8) or (b.toInt() and 0xff) }

        /** avcC from SPS and PPS NAL units (no start codes), as MediaCodec gives in csd-0/csd-1 (minus start codes). */
        fun avcC(sps: ByteArray, pps: ByteArray): ByteArray = ByteArrayOutputStream().apply {
            DataOutputStream(this).apply {
                writeByte(1); writeByte(sps[1].toInt()); writeByte(sps[2].toInt()); writeByte(sps[3].toInt())
                writeByte(0xff); writeByte(0xe1); writeShort(sps.size); write(sps)
                writeByte(1); writeShort(pps.size); write(pps)
            }
        }.toByteArray()

        /** NAL units of an Annex B buffer (start codes removed, trailing zeros kept per spec off). */
        fun annexB(buf: ByteBuffer): List<ByteArray> {
            val b = ByteArray(buf.remaining()); buf.duplicate().get(b)
            val starts = ArrayList<Int>()
            var i = 0
            while (i + 2 < b.size) {
                if (b[i] == 0.toByte() && b[i + 1] == 0.toByte() && b[i + 2] == 1.toByte()) { starts += i + 3; i += 3 } else i++
            }
            return starts.mapIndexed { k, s ->
                var e = if (k + 1 < starts.size) starts[k + 1] - 3 else b.size
                while (e > s && b[e - 1] == 0.toByte()) e--
                b.copyOfRange(s, e)
            }
        }

        /** An encoder's Annex B access unit as length-prefixed (4-byte) NAL units, parameter sets dropped. */
        fun lengthPrefixed(nals: List<ByteArray>, keepTypes: (ByteArray) -> Boolean): ByteArray = ByteArrayOutputStream().apply {
            DataOutputStream(this).apply { for (n in nals) if (keepTypes(n)) { writeInt(n.size); write(n) } }
        }.toByteArray()
    }
}
