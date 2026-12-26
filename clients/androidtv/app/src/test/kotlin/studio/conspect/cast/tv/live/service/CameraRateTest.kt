package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

class CameraRateTest {
    @Test fun saysWhatTheCameraDeliveredAndWhatTheEncoderTook() {
        val lines = ArrayList<String>()
        val r = CameraRate(1_000_000_000L) { lines += it }
        // 10 frames in 1 s from the camera (100 ms apart), the encoder takes every other one.
        for (i in 0..10) r.frame(i % 2 == 0, 3_000_000, i * 100_000_000L)
        assertEquals(listOf("rate camera_fps=11.0 taken_fps=6.0 hand_max_ms=3 camera_gap_max_ms=100"), lines)
    }
}
