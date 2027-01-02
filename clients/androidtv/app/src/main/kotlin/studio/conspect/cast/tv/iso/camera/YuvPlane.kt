package studio.conspect.cast.tv.iso.camera

import java.nio.ByteBuffer

/** Copy one uncropped plane between distinct images. U and V may share backing storage
 * within an image; do not touch intervening bytes, row padding, or caller cursors. */
internal fun copyPlane(
    source: ByteBuffer, sourceRow: Int, sourcePixel: Int,
    target: ByteBuffer, targetRow: Int, targetPixel: Int,
    width: Int, height: Int,
) {
    require(width > 0 && height > 0 && !target.isReadOnly)
    fun validate(buffer: ByteBuffer, row: Int, pixel: Int) {
        require(pixel > 0)
        val span = (width - 1L) * pixel + 1
        require(row >= span && (height - 1L) * row + span <= buffer.remaining())
    }
    validate(source, sourceRow, sourcePixel)
    validate(target, targetRow, targetPixel)
    val src = source.duplicate()
    val dst = target.duplicate()
    // Strided rows go through arrays in bulk (run 51904479070: one get/put per byte is the slow path on ART).
    val inSpan = (width - 1) * sourcePixel + 1
    val outSpan = (width - 1) * targetPixel + 1
    val rowIn = if (sourcePixel == 1 && targetPixel == 1) null else ByteArray(inSpan)
    val rowOut = if (rowIn == null) null else ByteArray(outSpan)
    for (y in 0 until height) {
        val from = source.position() + y * sourceRow
        val to = target.position() + y * targetRow
        if (rowIn == null || rowOut == null) {
            src.limit(from + width)
            src.position(from)
            dst.position(to)
            dst.put(src)
        } else {
            src.limit(src.capacity()); src.position(from); src.get(rowIn, 0, inSpan)
            // Read-modify-write: the other plane's interleaved bytes between our samples keep their values.
            dst.limit(dst.capacity()); dst.position(to); dst.get(rowOut, 0, outSpan)
            for (x in 0 until width) rowOut[x * targetPixel] = rowIn[x * sourcePixel]
            dst.position(to); dst.put(rowOut, 0, outSpan)
        }
    }
}

/**
 * Nearest-neighbour resample of one plane into a smaller one (a live step down from the camera's capture size,
 * #1070 (b)). Never reads outside the source plane or writes outside the target's [width] x [height] samples.
 */
internal fun scalePlane(
    source: ByteBuffer, sourceRow: Int, sourcePixel: Int, sourceWidth: Int, sourceHeight: Int,
    target: ByteBuffer, targetRow: Int, targetPixel: Int, width: Int, height: Int,
) {
    require(width in 1..sourceWidth && height in 1..sourceHeight)
    resamplePlane(source, sourceRow, sourcePixel, sourceWidth, sourceHeight, target, targetRow, targetPixel, width, height)
}

/**
 * As [scalePlane], in either direction: a camera that cannot give the sent size (another camera after a switch)
 * feeds the same encoder size, nearest-neighbour (lead, #1070: keep the sent size).
 */
internal fun resamplePlane(
    source: ByteBuffer, sourceRow: Int, sourcePixel: Int, sourceWidth: Int, sourceHeight: Int,
    target: ByteBuffer, targetRow: Int, targetPixel: Int, width: Int, height: Int,
) {
    require(width >= 1 && height >= 1 && sourceWidth >= 1 && sourceHeight >= 1 && !target.isReadOnly)
    require((sourceHeight - 1L) * sourceRow + (sourceWidth - 1L) * sourcePixel < source.remaining())
    require((height - 1L) * targetRow + (width - 1L) * targetPixel < target.remaining())
    // Row-bulk (lead, run 51904479070: hand_max_ms ~600 at 1.9-4.4 fps on the emulator). One absolute get/put per
    // byte through a direct ByteBuffer is ~345k JNI-backed calls per 640x360 frame; interpreted (a debug build on ART)
    // that cost hundreds of ms per frame and capped the camera rate. Now each needed source row is read in bulk into
    // an array, sampled there, and the target row written in bulk (pixel stride 1) or in place.
    val sp = source.position(); val tp = target.position()
    val xs = IntArray(width) { x -> (x.toLong() * sourceWidth / width).toInt() * sourcePixel }
    val srcSpan = (sourceWidth - 1) * sourcePixel + 1
    val rowIn = ByteArray(srcSpan)
    val rowOut = ByteArray(if (targetPixel == 1) width else (width - 1) * targetPixel + 1)
    val src = source.duplicate()
    val dst = target.duplicate()
    for (y in 0 until height) {
        val from = sp + (y.toLong() * sourceHeight / height).toInt() * sourceRow
        src.limit(src.capacity()); src.position(from); src.limit(from + srcSpan)
        src.get(rowIn, 0, srcSpan)
        val to = tp + y * targetRow
        if (targetPixel == 1) {
            for (x in 0 until width) rowOut[x] = rowIn[xs[x]]
            dst.position(to); dst.put(rowOut, 0, width)
        } else {
            // Interleaved chroma: the row is read, only this plane's samples changed, and written back, so the other
            // plane's bytes in between keep their values (the planes are written one after the other, never at once).
            val span = rowOut.size
            dst.limit(dst.capacity()); dst.position(to); dst.get(rowOut, 0, span)
            for (x in 0 until width) rowOut[x * targetPixel] = rowIn[xs[x]]
            dst.position(to); dst.put(rowOut, 0, span)
        }
    }
}
