package studio.conspect.cast.tv.iso.store

import java.io.File
import java.io.RandomAccessFile
import java.nio.ByteBuffer
import java.nio.channels.FileChannel

/**
 * Fragmented MP4 durability (#1070, lead: an abrupt end may lose a few seconds, never the take).
 *
 * The live ISO is written as `ftyp` + `moov` (with `mvex`, written before any media) and then one `moof`+`mdat` pair
 * per 1 s fragment, each flushed and fsynced off the encoder thread. Nothing is ever rewritten in place, so a
 * process kill, a crash or a flat battery leaves a prefix of the file. [lastCompleteFragmentEnd] finds where the last
 * whole fragment ends and [truncateToFragments] cuts the torn tail, after which the file plays to that point.
 *
 * No 4 GB ceiling: every box size is read as 32-bit or 64-bit (`largesize`), offsets are Long, and the
 * fragment writer uses `trun` data offsets relative to each `moof`; each `mdat` holds only one fragment.
 */
internal object IsoFragments {
    private const val FTYP = 0x66747970
    private const val MOOV = 0x6d6f6f76
    private const val MOOF = 0x6d6f6f66
    private const val MDAT = 0x6d646174
    private const val MVEX = 0x6d766578
    private const val FREE = 0x66726565
    private const val SKIP = 0x736b6970
    private const val MFRA = 0x6d667261
    private const val UUID = 0x75756964

    data class Box(val type: Int, val offset: Long, val size: Long, val header: Int)

    /** The scan of one file: its whole top-level boxes, where whole boxes end, and whether a torn box follows. */
    data class Layout(val boxes: List<Box>, val wholeEnd: Long, val length: Long, val scanLimited: Boolean) {
        val torn: Boolean get() = !scanLimited && wholeEnd < length
        val fragmented: Boolean get() = boxes.any { it.type == MOOV } && boxes.any { it.type == MOOF }
    }

    const val MAX_TOP_LEVEL_BOXES = 1_000_000

    /** Top-level boxes, stopping at the first one that does not fit in the file (a torn tail). Never throws on data. */
    fun scan(channel: FileChannel, maxBoxes: Int = MAX_TOP_LEVEL_BOXES): Layout {
        val length = channel.size()
        val head = ByteBuffer.allocate(16)
        val boxes = ArrayList<Box>()
        var offset = 0L
        while (offset < length && boxes.size < maxBoxes) {
            if (length - offset < 8) break
            head.clear().limit(8)
            if (!readFully(channel, head, offset)) break
            head.flip()
            var size = head.int.toLong() and 0xffffffffL
            val type = head.int
            var header = 8
            if (size == 1L) {
                if (length - offset < 16) break
                head.clear().limit(8)
                if (!readFully(channel, head, offset + 8)) break
                head.flip()
                size = head.long
                header = 16
            } else if (size == 0L) {
                // "to the end of file": only an unfinished writer leaves this; not a whole box.
                break
            }
            if (size < header || size > length - offset) break
            boxes += Box(type, offset, size, header)
            offset += size
        }
        return Layout(boxes, offset, length, scanLimited = offset < length && boxes.size >= maxBoxes)
    }

    private fun readFully(channel: FileChannel, buf: ByteBuffer, at: Long): Boolean {
        var pos = at
        while (buf.hasRemaining()) {
            val n = channel.read(buf, pos)
            if (n <= 0) return false
            pos += n
        }
        return true
    }

    /**
     * Where the playable prefix ends: after the last `mdat` that follows a `moof`, with the header (`ftyp`, `moov`
     * with `mvex`) first. -1 when there is no whole fragment (nothing to keep).
     */
    fun lastCompleteFragmentEnd(layout: Layout, hasMvex: Boolean): Long {
        val b = layout.boxes
        if (layout.scanLimited || !hasMvex || b.none { it.type == MOOV }) return -1
        var end = -1L
        var moofSeen = false
        for (box in b) {
            when (box.type) {
                MOOF -> moofSeen = true
                MDAT -> if (moofSeen) { end = box.offset + box.size; moofSeen = false }
                FREE, SKIP, UUID, MFRA, FTYP, MOOV -> {}
                else -> {}
            }
        }
        return end
    }

    /** Whether the `moov` box carries `mvex` (a fragmented movie). */
    fun hasMvex(channel: FileChannel, layout: Layout): Boolean {
        val moov = layout.boxes.firstOrNull { it.type == MOOV } ?: return false
        val head = ByteBuffer.allocate(8)
        var at = moov.offset + moov.header
        val end = moov.offset + moov.size
        while (at + 8 <= end) {
            head.clear()
            if (!readFully(channel, head, at)) return false
            head.flip()
            val size = head.int.toLong() and 0xffffffffL
            val type = head.int
            if (type == MVEX) return true
            if (size < 8) return false
            at += size
        }
        return false
    }

    private fun child(ch: FileChannel, start: Long, end: Long, want: Int): Box? {
        val head = ByteBuffer.allocate(16)
        var at = start
        while (at + 8 <= end) {
            head.clear().limit(8)
            if (!readFully(ch, head, at)) return null
            head.flip()
            var size = head.int.toLong() and 0xffffffffL
            val type = head.int
            var header = 8
            if (size == 1L) {
                head.clear().limit(8); if (!readFully(ch, head, at + 8)) return null; head.flip(); size = head.long; header = 16
            }
            if (size < header || at + size > end) return null
            if (type == want) return Box(type, at, size, header)
            at += size
        }
        return null
    }

    private fun children(ch: FileChannel, parent: Box, want: Int): List<Box> {
        val out = ArrayList<Box>()
        var at = parent.offset + parent.header
        val end = parent.offset + parent.size
        while (true) {
            val b = child(ch, at, end, want) ?: break
            out += b; at = b.offset + b.size
        }
        return out
    }

    private fun read(ch: FileChannel, at: Long, n: Int): ByteBuffer? =
        ByteBuffer.allocate(n).takeIf { readFully(ch, it, at) }?.also { it.flip() }

    /** One track's header facts from `moov`: id, media timescale, and where its duration fields are. */
    data class TrackHeader(val id: Int, val timescale: Long, val tkhdDurationAt: Long, val tkhdV1: Boolean,
        val mdhdDurationAt: Long, val mdhdV1: Boolean, val defaultDuration: Long)

    data class Durations(val movieTimescale: Long, val mvhdDurationAt: Long, val mvhdV1: Boolean,
        val tracks: List<TrackHeader>, val endTicks: Map<Int, Long>, val mehdAt: Long, val mehdV1: Boolean) {
        /** Each track's span in microseconds (0 when it has no sample). */
        fun trackUs(): Map<Int, Long> = tracks.associate { t -> t.id to (endTicks[t.id] ?: 0L) * 1_000_000L / t.timescale }
        val movieTicks: Long get() = tracks.maxOfOrNull { t -> (endTicks[t.id] ?: 0L) * movieTimescale / t.timescale } ?: 0L
    }

    /**
     * The real span of a fragmented movie from its own fragments (each traf: tfdt + the sum of its trun durations,
     * falling back to tfhd / trex defaults). Null when the file is not a fragmented movie. Never throws on data.
     */
    fun durations(ch: FileChannel, layout: Layout = scan(ch)): Durations? {
        if (layout.scanLimited) return null
        val moov = layout.boxes.firstOrNull { it.type == MOOV } ?: return null
        val mvex = child(ch, moov.offset + moov.header, moov.offset + moov.size, MVEX) ?: return null
        val mvhd = child(ch, moov.offset + moov.header, moov.offset + moov.size, fourcc("mvhd")) ?: return null
        val mv = read(ch, mvhd.offset + mvhd.header, 4) ?: return null
        val mvV1 = (mv.get(0).toInt() and 0xff) == 1
        val movieTs = read(ch, mvhd.offset + mvhd.header + (if (mvV1) 20 else 12), 4)?.int?.toLong()?.and(0xffffffffL) ?: return null
        val trex = children(ch, mvex, fourcc("trex")).mapNotNull { b ->
            read(ch, b.offset + b.header + 4, 16)?.let { it.int to (it.apply { position(8) }.int.toLong() and 0xffffffffL) }
        }.toMap()
        val tracks = children(ch, moov, fourcc("trak")).mapNotNull { trak ->
            val tkhd = child(ch, trak.offset + trak.header, trak.offset + trak.size, fourcc("tkhd")) ?: return@mapNotNull null
            val tv = read(ch, tkhd.offset + tkhd.header, 4) ?: return@mapNotNull null
            val tV1 = (tv.get(0).toInt() and 0xff) == 1
            val id = read(ch, tkhd.offset + tkhd.header + (if (tV1) 20 else 12), 4)?.int ?: return@mapNotNull null
            val mdia = child(ch, trak.offset + trak.header, trak.offset + trak.size, fourcc("mdia")) ?: return@mapNotNull null
            val mdhd = child(ch, mdia.offset + mdia.header, mdia.offset + mdia.size, fourcc("mdhd")) ?: return@mapNotNull null
            val mdV1 = (read(ch, mdhd.offset + mdhd.header, 1)?.get(0)?.toInt()?.and(0xff) ?: return@mapNotNull null) == 1
            val ts = read(ch, mdhd.offset + mdhd.header + (if (mdV1) 20 else 12), 4)?.int?.toLong()?.and(0xffffffffL)
                ?.takeIf { it > 0 } ?: return@mapNotNull null
            TrackHeader(id, ts, tkhd.offset + tkhd.header + (if (tV1) 28 else 20), tV1,
                mdhd.offset + mdhd.header + (if (mdV1) 24 else 16), mdV1, trex[id] ?: 0L)
        }
        if (tracks.isEmpty()) return null
        val defaults = tracks.associate { it.id to it.defaultDuration }
        val end = HashMap<Int, Long>()
        val whole = lastCompleteFragmentEnd(layout, true)
        for (moof in layout.boxes) {
            if (moof.type != MOOF || moof.offset + moof.size > whole) continue
            for (traf in children(ch, moof, fourcc("traf"))) {
                val tfhd = child(ch, traf.offset + traf.header, traf.offset + traf.size, fourcc("tfhd")) ?: continue
                val th = read(ch, tfhd.offset + tfhd.header, minOf(40L, tfhd.size - tfhd.header).toInt()) ?: continue
                val tfFlags = th.int and 0xffffff
                val id = th.int
                if (tfFlags and 0x01 != 0) th.long
                if (tfFlags and 0x02 != 0) th.int
                var defaultDur = defaults[id] ?: 0L
                if (tfFlags and 0x08 != 0) defaultDur = th.int.toLong() and 0xffffffffL
                val tfdt = child(ch, traf.offset + traf.header, traf.offset + traf.size, fourcc("tfdt"))
                val base = tfdt?.let { b ->
                    read(ch, b.offset + b.header, 12)?.let { r -> val v = r.get(0).toInt() and 0xff; r.position(4); if (v == 1) r.long else r.int.toLong() and 0xffffffffL }
                } ?: (end[id] ?: 0L)
                var sum = 0L
                for (trun in children(ch, traf, fourcc("trun"))) {
                    val body = read(ch, trun.offset + trun.header, (trun.size - trun.header).toInt()) ?: continue
                    val flags = body.int and 0xffffff
                    val n = body.int
                    if (flags and 0x01 != 0) body.int
                    if (flags and 0x04 != 0) body.int
                    val per = listOf(0x100, 0x200, 0x400, 0x800).count { flags and it != 0 }
                    if (n < 0 || body.remaining() < n.toLong() * per * 4) continue
                    for (k in 0 until n) {
                        sum += if (flags and 0x100 != 0) body.int.toLong() and 0xffffffffL else defaultDur
                        repeat(per - (if (flags and 0x100 != 0) 1 else 0)) { body.int }
                    }
                }
                end[id] = maxOf(end[id] ?: 0L, base + sum)
            }
        }
        val mehd = child(ch, mvex.offset + mvex.header, mvex.offset + mvex.size, fourcc("mehd"))
        val mehdV1 = mehd != null && (read(ch, mehd.offset + mehd.header, 1)?.get(0)?.toInt()?.and(0xff) == 1)
        return Durations(movieTs, mvhd.offset + mvhd.header + (if (mvV1) 24 else 16), mvV1, tracks, end,
            mehd?.let { it.offset + it.header + 4 } ?: -1L, mehdV1)
    }

    /**
     * Writes the real spans into mvhd, every tkhd and mdhd, and mehd (fragmented movies are written with "unknown",
     * which Android's MediaExtractor reports as no duration: run 51873903508 quarantined every live ISO take that way).
     * Only fixed-size fields are rewritten in place; a crash during it leaves the old values. Returns the spans.
     */
    fun patchDurations(file: File): Durations? = RandomAccessFile(file, "rw").use { raf ->
        val ch = raf.channel
        val d = durations(ch) ?: return null
        fun put(at: Long, v1: Boolean, value: Long) {
            val b = if (v1) ByteBuffer.allocate(8).putLong(value) else ByteBuffer.allocate(4).putInt(minOf(value, 0xffffffffL).toInt())
            b.flip(); while (b.hasRemaining()) ch.write(b, at + b.position())
        }
        put(d.mvhdDurationAt, d.mvhdV1, d.movieTicks)
        for (t in d.tracks) {
            val ticks = d.endTicks[t.id] ?: 0L
            put(t.tkhdDurationAt, t.tkhdV1, ticks * d.movieTimescale / t.timescale)
            put(t.mdhdDurationAt, t.mdhdV1, ticks)
        }
        if (d.mehdAt >= 0) put(d.mehdAt, d.mehdV1, d.movieTicks)
        ch.force(true)
        d
    }

    private fun fourcc(s: String): Int = s.toByteArray(Charsets.US_ASCII).fold(0) { a, b -> (a shl 8) or (b.toInt() and 0xff) }

    /** Result of making a fragmented take playable after an abrupt end. */
    data class Repair(val keptBytes: Long, val cutBytes: Long, val fragments: Int)

    /**
     * Cuts a torn tail back to the last whole fragment (fsynced). Null when the file is not a fragmented movie with
     * at least one whole fragment; then nothing is changed.
     */
    fun truncateToFragments(file: File, maxBoxes: Int = MAX_TOP_LEVEL_BOXES): Repair? = RandomAccessFile(file, "rw").use { raf ->
        val ch = raf.channel
        val layout = scan(ch, maxBoxes)
        if (!layout.fragmented) return null
        val end = lastCompleteFragmentEnd(layout, hasMvex(ch, layout))
        if (end <= 0) return null
        val cut = layout.length - end
        if (cut > 0) {
            ch.truncate(end)
            ch.force(true)
        }
        Repair(end, cut, layout.boxes.count { it.type == MOOF && it.offset < end })
    }.also { patchDurations(file) }
}
