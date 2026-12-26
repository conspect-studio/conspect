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

    /** Lead (#1070): a camera smaller than the sent size (after a switch) is resampled up, the sent size kept. */
    @Test fun resampleGrowsASmallerPlaneByNearestNeighbour() {
        val src = ByteBuffer.wrap(byteArrayOf(1, 2, 3, 4))   // 2x2
        val dst = ByteBuffer.allocate(16)
        studio.conspect.cast.tv.iso.camera.resamplePlane(src, 2, 1, 2, 2, dst, 4, 1, 4, 4)
        assertEquals(listOf<Byte>(1, 1, 2, 2, 1, 1, 2, 2, 3, 3, 4, 4, 3, 3, 4, 4), dst.array().toList())
    }

    /** The row-bulk path (run 51904479070) writes only this plane's samples into an interleaved target: U written
     *  after V (sharing storage, offset by one) leaves every V byte as it was. */
    @Test fun interleavedTargetsKeepTheOtherPlanesBytes() {
        val w = 8; val h = 4
        val u = java.nio.ByteBuffer.allocateDirect(w * h).apply { for (i in 0 until w * h) put(i, (10 + i).toByte()) }
        val v = java.nio.ByteBuffer.allocateDirect(w * h).apply { for (i in 0 until w * h) put(i, (100 + i).toByte()) }
        val nv = java.nio.ByteBuffer.allocateDirect(w * h / 2 + 1)
        studio.conspect.cast.tv.iso.camera.scalePlane(v, w, 1, w, h, nv.duplicate().apply { position(1) }, w, 2, w / 2, h / 2)
        studio.conspect.cast.tv.iso.camera.scalePlane(u, w, 1, w, h, nv.duplicate(), w, 2, w / 2, h / 2)
        for (y in 0 until h / 2) for (x in 0 until w / 2) {
            org.junit.Assert.assertEquals((10 + y * 2 * w + x * 2).toByte(), nv.get(y * w + x * 2))
            org.junit.Assert.assertEquals((100 + y * 2 * w + x * 2).toByte(), nv.get(y * w + x * 2 + 1))
        }
        val cu = java.nio.ByteBuffer.allocateDirect(w * h + 1)
        studio.conspect.cast.tv.iso.camera.copyPlane(v, w, 1, cu.duplicate().apply { position(1) }, w * 2, 2, w / 2, h / 2)
        studio.conspect.cast.tv.iso.camera.copyPlane(u, w, 1, cu.duplicate(), w * 2, 2, w / 2, h / 2)
        for (y in 0 until h / 2) for (x in 0 until w / 2) {
            org.junit.Assert.assertEquals((10 + y * w + x).toByte(), cu.get(y * w * 2 + x * 2))
            org.junit.Assert.assertEquals((100 + y * w + x).toByte(), cu.get(y * w * 2 + x * 2 + 1))
        }
    }
}
