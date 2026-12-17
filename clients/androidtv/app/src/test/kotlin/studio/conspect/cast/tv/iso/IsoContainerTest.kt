package studio.conspect.cast.tv.iso

import java.io.File
import java.nio.ByteBuffer
import org.junit.Assert.*
import org.junit.Test

class IsoContainerTest {
    private fun box(name: String, size: Int = 9) = ByteBuffer.allocate(9)
        .putInt(size).put(name.toByteArray()).put(1).array()
    private val header = box("ftyp") + box("moov")
    private fun valid(bytes: ByteArray): Boolean {
        val file = File.createTempFile("take", ".mp4")
        return try {
            file.writeBytes(bytes)
            file.inputStream().use { completeIsoContainer(it.channel) }
        } finally { file.delete() }
    }

    @Test fun rejectsShortMediaAfterReadableMetadata() {
        assertTrue(valid(header + box("mdat")))
        assertFalse(valid(header + box("mdat", 4096)))
        assertFalse(valid(header + box("mdat") + byteArrayOf(1)))
        assertFalse(valid(header))
        assertFalse(valid(box("mdat")))
    }

    @Test fun extendedLengthsRespectRealFileBounds() {
        fun extended(n: Long) = ByteBuffer.allocate(17).putInt(1).put("mdat".toByteArray()).putLong(n).put(1).array()
        assertTrue(valid(header + extended(17)))
        for (size in listOf(-1L, 0L, 15L, 18L, Long.MAX_VALUE)) assertFalse(valid(header + extended(size)))
        assertFalse(valid(header + box("mdat", 1)))
        assertFalse(valid(header + box("mdat", 0)))
    }

    @Test fun acceptsBothRealTestClipsAndRejectsCutTails() {
        for (asset in listOf("silent.mp4", "tone.mp4")) {
            val bytes = File("src/androidTest/assets/iso/$asset").readBytes()
            assertTrue(valid(bytes))
            assertFalse(valid(bytes.copyOf(bytes.size - 1)))
        }
    }
}
