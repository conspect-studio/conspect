package studio.conspect.cast.tv.live.service

import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.iso.store.IsoClipStore.Status
import studio.conspect.cast.tv.live.media.IsoStartupSamples
import studio.conspect.cast.tv.live.media.hasTrailingPictureGap

class IsoPublicationTest {
    @get:Rule val folder = TemporaryFolder()

    @Test fun abandonedOpensAndFaultRetriesDoNotRepeatTheOperatorSaveAlert() {
        repeat(12) { assertFalse(shouldAlertIsoSave(operatorStop = false, published = false)) }
        assertFalse(shouldAlertIsoSave(operatorStop = true, published = true))
        assertTrue(shouldAlertIsoSave(operatorStop = true, published = false))
    }

    @Test fun trailingCameraLossUsesTheStopRequestNotTheEndOfDrain() {
        assertTrue(hasTrailingPictureGap(null, 5_000))
        assertTrue(hasTrailingPictureGap(4_000, 5_000))
        assertFalse(hasTrailingPictureGap(4_400, 5_000)) // jitter at two frames per second
        assertFalse(hasTrailingPictureGap(5_050, 5_000)) // final picture arrived during drain
    }

    @Test fun aRecoveredCameraGapMakesACleanCloseInterrupted() {
        assertEquals(Status.INTERRUPTED, isoPublicationStatus(Status.COMPLETE, finished = true,
            startupComplete = true, soundLost = false, pictureGap = true))
    }

    @Test fun libraryRetainsInterruptedStatusAfterStartupLossOnEitherTrack() {
        val store = IsoClipStore(folder.root, reserveBytes = 0, usableBytes = { Long.MAX_VALUE },
            syncMedia = {}, validator = { file, _ -> file.length() > 0 })
        for (video in listOf(true, false)) {
            val take = store.reserve(microphone = true, expectedBytes = 240)
            val early = IsoStartupSamples<Int>()
            repeat(240) { i -> assertTrue(early.offer(i % 2 == 0) { i }) }
            assertFalse(early.offer(video) { error("full") })
            take.file.outputStream().use { out -> early.drain { out.write(it) } }
            assertEquals(!video, early.soundLost)
            val status = isoPublicationStatus(Status.COMPLETE, true, early.complete, early.soundLost)
            store.publish(take.id, status)
            assertEquals(Status.INTERRUPTED, store.list().single { it.id == take.id }.status)
        }
    }

    @Test fun cleanFinishPreservesTheRequestedStatus() {
        for (status in listOf(Status.COMPLETE, Status.LOW_SPACE, Status.INTERRUPTED)) {
            assertEquals(status, isoPublicationStatus(status, true, true, false))
        }
    }

    @Test fun failedFinishOrPcmLossInterruptsEvenWithCompleteStartup() {
        assertEquals(Status.INTERRUPTED, isoPublicationStatus(Status.COMPLETE, false, true, false))
        assertEquals(Status.INTERRUPTED, isoPublicationStatus(Status.COMPLETE, true, true, true))
    }
}
