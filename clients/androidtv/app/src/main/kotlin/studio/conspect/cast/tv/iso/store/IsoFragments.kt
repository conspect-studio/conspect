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
 * No 4 GB ceiling: every box size is read as 32-bit or 64-bit (`largesize`), offsets are Long, and the media3
 * fragment writer puts a 64-bit base offset in each `tfhd`; each `mdat` holds only one fragment.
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
    data class Layout(val boxes: List<Box>, val wholeEnd: Long, val length: Long) {
        val torn: Boolean get() = wholeEnd < length
        val fragmented: Boolean get() = boxes.any { it.type == MOOV } && boxes.any { it.type == MOOF }
    }

    /** Top-level boxes, stopping at the first one that does not fit in the file (a torn tail). Never throws on data. */
    fun scan(channel: FileChannel, maxBoxes: Int = 1_000_000): Layout {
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
        return Layout(boxes, offset, length)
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
        if (!hasMvex || b.none { it.type == MOOV }) return -1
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

    /** Result of making a fragmented take playable after an abrupt end. */
    data class Repair(val keptBytes: Long, val cutBytes: Long, val fragments: Int)

    /**
     * Cuts a torn tail back to the last whole fragment (fsynced). Null when the file is not a fragmented movie with
     * at least one whole fragment; then nothing is changed.
     */
    fun truncateToFragments(file: File): Repair? = RandomAccessFile(file, "rw").use { raf ->
        val ch = raf.channel
        val layout = scan(ch)
        if (!layout.fragmented) return null
        val end = lastCompleteFragmentEnd(layout, hasMvex(ch, layout))
        if (end <= 0) return null
        val cut = layout.length - end
        if (cut > 0) {
            ch.truncate(end)
            ch.force(true)
        }
        Repair(end, cut, layout.boxes.count { it.type == MOOF && it.offset < end })
    }
}
