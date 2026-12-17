package studio.conspect.cast.tv.iso

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File

/** Synthetic Android test assets, not camera proof. Exercise the platform extractor without sensor permissions. */
@RunWith(AndroidJUnit4::class)
class IsoClipProbeInstrumentedTest {
    @Test fun validateTracksAndRejectTruncation() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        val clip = File.createTempFile("iso-probe-", ".mp4", instrumentation.targetContext.cacheDir)
        try {
            for ((asset, audio) in listOf("silent.mp4" to false, "tone.mp4" to true)) {
                instrumentation.context.assets.open("iso/$asset").use { input ->
                    clip.outputStream().use { output -> input.copyTo(output) }
                }
                val info = requireNotNull(IsoClipProbe.inspect(clip, audio))
                assertEquals(160, info.width)
                assertEquals(96, info.height)
                assertEquals(audio, info.hasAudio)
                assertTrue(info.durationUs in 900_000L..1_100_000L)
                assertNull(IsoClipProbe.inspect(clip, !audio))
                val header = clip.inputStream().use { input -> ByteArray(32).also { assertEquals(32, input.read(it)) } }
                clip.writeBytes(header)
                assertNull(IsoClipProbe.inspect(clip, audio))
            }
        } finally {
            clip.delete()
        }
    }
}
