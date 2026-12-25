package studio.conspect.cast.tv.live

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Test
import studio.conspect.cast.tv.iso.camera.scalePlane
import java.nio.ByteBuffer

/** #1070 (b): live encodes a step-down size from the ISO-size camera frame. */
class ScalePlaneTest {
    @Test fun halvesAPaddedPlaneWithoutTouchingRowPadding() {
        // 4x2 source with row stride 6 (2 padding bytes per row).
        val src = ByteBuffer.wrap(byteArrayOf(1, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99))
        val dst = ByteBuffer.wrap(ByteArray(6) { -1 })
        scalePlane(src, 6, 1, 4, 2, dst, 3, 1, 2, 1)
        assertArrayEquals(byteArrayOf(1, 3, -1, -1, -1, -1), dst.array())
    }

    @Test fun readsInterleavedChromaByPixelStride() {
        // Interleaved UV (pixel stride 2): U samples at even offsets.
        val src = ByteBuffer.wrap(byteArrayOf(10, 0, 11, 0, 12, 0, 13, 0))
        val dst = ByteBuffer.wrap(ByteArray(2))
        scalePlane(src, 8, 2, 4, 1, dst, 2, 1, 2, 1)
        assertArrayEquals(byteArrayOf(10, 12), dst.array())
    }

    @Test fun sameSizeIsACopy() {
        val src = ByteBuffer.wrap(ByteArray(16) { it.toByte() })
        val dst = ByteBuffer.wrap(ByteArray(16))
        scalePlane(src, 4, 1, 4, 4, dst, 4, 1, 4, 4)
        assertEquals(src.array().toList(), dst.array().toList())
    }

    @Test(expected = IllegalArgumentException::class) fun refusesUpscaling() {
        scalePlane(ByteBuffer.allocate(4), 2, 1, 2, 2, ByteBuffer.allocate(16), 4, 1, 4, 4)
    }
}
