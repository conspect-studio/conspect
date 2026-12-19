package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Test
import java.io.File

class IsoClipProbeTest {
    @Test fun missingInputIsNotConclusiveEvidenceOfCorruption() {
        val missing = File("unavailable-${java.util.UUID.randomUUID()}.mp4")
        assertNull(IsoClipProbe.inspect(missing, false))
        assertThrows(java.io.IOException::class.java) { IsoClipProbe.inspectForPublication(missing, false) }
    }

    private val video = IsoTrack("video/avc", 3_000_000, true, 1920, 1080)
    private val audio = IsoTrack("audio/mp4a-latm", 2_990_000, true)

    @Test fun silentTakeDoesNotAllowAnAudioTrack() {
        assertNotNull(assessIso(listOf(video), false))
        assertNull(assessIso(listOf(video, audio), false))
    }

    @Test fun requestedMicMustHaveAnActualSample() {
        assertNull(assessIso(listOf(video), true))
        assertNull(assessIso(listOf(video, audio.copy(hasSample = false)), true))
        val info = requireNotNull(assessIso(listOf(audio, video), true))
        assertEquals(3_000_000L, info.durationUs)
        assertEquals(1920, info.width)
        assertEquals(1080, info.height)
        assertTrue(info.hasAudio)
    }

    @Test fun rejectMissingDuplicateAndUnexpectedTracks() {
        assertNull(assessIso(emptyList(), false))
        assertNull(assessIso(listOf(audio), true))
        assertNull(assessIso(listOf(video, video), false))
        assertNull(assessIso(listOf(video, audio, audio), true))
        assertNull(assessIso(listOf(video, audio.copy(mime = "text/plain")), true))
    }

    @Test fun invalidOrUnfinishedVideoIsNotReady() {
        for (bad in listOf(video.copy(durationUs = 0), video.copy(width = 0),
            video.copy(height = -1), video.copy(hasSample = false))) {
            assertNull(assessIso(listOf(bad), false))
        }
        assertNull(IsoClipProbe.inspect(File("nonexistent-take.mp4"), false))
    }
}
