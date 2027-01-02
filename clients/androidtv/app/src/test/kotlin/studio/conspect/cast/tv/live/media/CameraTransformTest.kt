package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertArrayEquals
import org.junit.Test

/** Every turn and mirror of a cropped camera transform comes back to the plain crop (the ImageReader's buffer). */
class CameraTransformTest {
    /** crop: u in [a, a+w], v in [b, b+h]; then the turn and mirror as GLConsumer composes them. */
    private fun matrix(turn: Int, mirror: Boolean, a: Float, b: Float, w: Float, h: Float): FloatArray {
        // Orientation part as (m0, m1, m4, m5) and the corner it starts from, on the unit square.
        var (m0, m1, m4, m5) = when (turn) { 0 -> listOf(1f, 0f, 0f, -1f); 90 -> listOf(0f, -1f, -1f, 0f)
            180 -> listOf(-1f, 0f, 0f, 1f); else -> listOf(0f, 1f, 1f, 0f) }
        if (mirror) { m0 = -m0; m1 = -m1 }
        // Translation so that the unit square maps onto itself, then scaled into the crop.
        val t12 = -minOf(0f, m0) - minOf(0f, m4); val t13 = -minOf(0f, m1) - minOf(0f, m5)
        return FloatArray(16).also {
            it[0] = m0 * w; it[1] = m1 * h; it[4] = m4 * w; it[5] = m5 * h
            it[12] = a + t12 * w; it[13] = b + t13 * h; it[10] = 1f; it[15] = 1f
        }
    }

    @Test fun everyTurnAndMirrorGivesThePlainCrop() {
        val want = FloatArray(16).also { it[0] = 0.9f; it[5] = -0.8f; it[12] = 0.05f; it[13] = 0.9f; it[10] = 1f; it[15] = 1f }
        for (turn in listOf(0, 90, 180, 270)) for (mirror in listOf(false, true)) {
            assertArrayEquals("turn $turn mirror $mirror", want, CameraTransform.raw(matrix(turn, mirror, 0.05f, 0.1f, 0.9f, 0.8f)), 1e-6f)
        }
        val plain = FloatArray(16).also { it[0] = 1f; it[5] = -1f; it[13] = 1f; it[10] = 1f; it[15] = 1f }
        assertArrayEquals(plain, CameraTransform.raw(matrix(0, false, 0f, 0f, 1f, 1f)), 1e-6f)
    }
}
