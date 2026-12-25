package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.PI
import kotlin.math.abs
import kotlin.math.sin

class SpliceFadeTest {
    private fun tone(frames: Int, phase: Double) = ShortArray(frames) { (20_000 * sin(phase + 2 * PI * 1000 * it / 48_000)).toInt().toShort() }

    private fun buf(s: ShortArray) = ByteBuffer.allocateDirect(s.size * 2).order(ByteOrder.nativeOrder()).also { it.asShortBuffer().put(s) }

    private fun read(b: ByteBuffer) = ShortArray(b.remaining() / 2).also { b.duplicate().order(ByteOrder.nativeOrder()).asShortBuffer().get(it) }

    /** Largest sample-to-sample jump; a 1 kHz tone at 20000 moves at most ~2620 per sample at 48 kHz. */
    private fun maxStep(x: ShortArray) = (1 until x.size).maxOf { abs(x[it] - x[it - 1]) }

    @Test fun aSpliceAfterATrimHasNoDiscontinuitySpike() {
        val before = tone(960, 0.0)          // ends near some value...
        val after = tone(960, 1.9)           // ...the kept audio resumes at an unrelated phase (frames were dropped)
        val raw = before + after
        assertTrue("the unfaded splice must jump", abs(raw[960] - raw[959]) > 5_000)
        val b = buf(after); SpliceFade.fadeIn(b, 1, 48_000)
        val faded = before + read(b)
        assertTrue("no click: step ${maxStep(faded)}", maxStep(faded) <= 2_700)
        assertEquals(0, read(b)[0].toInt())
        assertEquals(after[500], read(b)[500])   // past the 5 ms fade the audio is untouched
    }

    @Test fun stereoAndShortBuffers() {
        val s = ShortArray(100) { 10_000 }   // 50 stereo frames, shorter than the fade
        val b = buf(s); SpliceFade.fadeIn(b, 2, 48_000)
        val out = read(b)
        assertEquals(0, out[0].toInt()); assertEquals(0, out[1].toInt())
        assertTrue(out[98] > out[2])
    }
}
