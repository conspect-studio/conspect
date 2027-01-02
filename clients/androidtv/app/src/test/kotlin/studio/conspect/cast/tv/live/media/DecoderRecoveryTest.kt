package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class DecoderRecoveryTest {
    @Test fun rebuildsAtOnceAndBacksOffOnlyOnRepeatsNeverGivingUp() {
        val r = DecoderRecovery(windowMs = 10_000, freeRebuilds = 3, backoffMs = longArrayOf(250, 1_000, 2_000, 5_000))
        assertEquals(listOf(0L, 0L, 0L, 250L, 1_000L, 2_000L, 5_000L, 5_000L), (0 until 8).map { r.nextDelayMs(it * 10L) })
        // Errors spaced beyond the window are each rebuilt at once: an occasional fault never costs time.
        val q = DecoderRecovery()
        assertTrue((1..50).all { q.nextDelayMs(it * 20_000L) == 0L })
    }

    @Test fun inputSizeCoversAnUncompressedFrame() {
        assertEquals(1 shl 20, VideoDecoder.maxInputSize(320, 240))
        assertEquals(1920 * 1088 * 3 / 2, VideoDecoder.maxInputSize(1920, 1088))
    }
}
