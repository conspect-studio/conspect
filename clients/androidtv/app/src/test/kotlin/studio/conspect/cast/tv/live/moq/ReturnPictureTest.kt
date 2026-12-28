package studio.conspect.cast.tv.live.moq

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ReturnPictureTest {
    @Test fun stalledPictureDetachesButLateDestructionCannotRetireReplacement() {
        val old = Any()
        val replacement = Any()
        assertTrue(shouldDetachPicture(old, old))
        assertFalse(shouldDetachPicture(replacement, old))
        assertFalse(shouldDetachPicture(null, old))
    }

    @Test fun requiredVideoWaitsForRenderEvenBeforeFirstKeyframe() {
        assertFalse(audioEstablishesLive(optionalPicture = false, expectsPicture = true))
        assertTrue(audioEstablishesLive(optionalPicture = true, expectsPicture = true))
        assertTrue(audioEstablishesLive(optionalPicture = false, expectsPicture = false))
    }
    @Test fun staleDecoderCannotFlushReplacementEvenOnSameSurface() {
        val generation = PictureGeneration()
        val previous = generation.attach()
        generation.retire()
        assertFalse(generation.current(previous))
        val next = generation.attach()
        assertFalse(generation.current(previous))
        assertTrue(generation.current(next))
    }

    @Test fun soundStartsAndEstablishesLiveBeforeOptionalPicture() {
        val gate = studio.conspect.cast.tv.live.media.FeedGate(hasVideo = true, hasAudio = true)
        gate.begin(1)
        gate.resyncVideo()
        assertTrue(gate.admitAudio(1, 1000))
        assertFalse(gate.admitVideo(1, 2000, false))
        assertTrue(audioEstablishesLive(true, true))
        assertTrue(audioEstablishesLive(true, false))
        assertFalse(audioEstablishesLive(false, true))
        assertTrue(gate.admitVideo(1, 3000, true))
    }

    @Test fun lateAttachAndReplacementWaitForKeyframes() {
        val first = Any()
        val second = Any()
        assertFalse(pictureReady(null, null, true))
        assertFalse(pictureReady(null, first, false))
        assertTrue(pictureReady(null, first, true))
        assertTrue(pictureReady(first, first, false))
        assertFalse(pictureReady(first, null, true))
        assertFalse(pictureReady(first, second, false))
        assertTrue(pictureReady(first, second, true))
    }
}
