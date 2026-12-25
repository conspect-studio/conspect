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
    for (y in 0 until height) {
        val from = source.position() + y * sourceRow
        val to = target.position() + y * targetRow
        if (sourcePixel == 1 && targetPixel == 1) {
            src.limit(from + width)
            src.position(from)
            dst.position(to)
            dst.put(src)
        } else {
            for (x in 0 until width) dst.put(to + x * targetPixel, src.get(from + x * sourcePixel))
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
    require(width in 1..sourceWidth && height in 1..sourceHeight && !target.isReadOnly)
    require((sourceHeight - 1L) * sourceRow + (sourceWidth - 1L) * sourcePixel < source.remaining())
    require((height - 1L) * targetRow + (width - 1L) * targetPixel < target.remaining())
    val sp = source.position(); val tp = target.position()
    val xs = IntArray(width) { x -> (x.toLong() * sourceWidth / width).toInt() * sourcePixel }
    for (y in 0 until height) {
        val from = sp + (y.toLong() * sourceHeight / height).toInt() * sourceRow
        val to = tp + y * targetRow
        for (x in 0 until width) target.put(to + x * targetPixel, source.get(from + xs[x]))
    }
}
