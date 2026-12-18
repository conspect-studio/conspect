package studio.conspect.cast.tv.iso.camera

import java.nio.ByteBuffer
import org.junit.Assert.*
import org.junit.Test

class YuvPlaneTest {
    @Test fun copiesPaddedLumaWithoutReadingMissingLastRowPaddingOrMovingCursors() {
        val source = ByteBuffer.wrap(byteArrayOf(0, 1, 2, 3, 0, 0, 4, 5, 6)).asReadOnlyBuffer().apply { position(1) }
        val target = ByteBuffer.allocateDirect(8).apply { position(1) }
        copyPlane(source, 5, 1, target, 4, 1, 3, 2)
        assertEquals(1, source.position())
        assertEquals(1, target.position())
        assertEquals(listOf(0, 1, 2, 3, 0, 4, 5, 6), (0..7).map { target[it].toInt() })
    }

    @Test fun planarAndOverlappingChromaRespectPixelStrideAndPlaneOrder() {
        val chroma = ByteBuffer.allocateDirect(8)
        val u = ByteBuffer.wrap(byteArrayOf(1, 2, 3, 4))
        val v = ByteBuffer.wrap(byteArrayOf(5, 6, 7, 8))
        copyPlane(u, 2, 1, chroma.duplicate().apply { position(1) }, 4, 2, 2, 2)
        copyPlane(v, 2, 1, chroma, 4, 2, 2, 2)
        assertEquals(listOf(5, 1, 6, 2, 7, 3, 8, 4), (0..7).map { chroma[it].toInt() })
        val decoded = ByteBuffer.allocate(4)
        copyPlane(chroma.duplicate().apply { position(1) }, 4, 2, decoded, 2, 1, 2, 2)
        assertEquals(u, decoded)
    }

    @Test fun rejectsTruncationAndImpossibleStridesBeforeWriting() {
        for ((row, pixel) in listOf(3 to 2, 2 to 1, Int.MAX_VALUE to 1, 4 to 0, 4 to -1)) {
            val target = ByteBuffer.allocate(4)
            assertThrows(IllegalArgumentException::class.java) {
                copyPlane(ByteBuffer.wrap(byteArrayOf(1, 2, 3)), row, pixel, target, 2, 1, 2, 2)
            }
            assertEquals(ByteBuffer.allocate(4), target)
        }
    }
}
