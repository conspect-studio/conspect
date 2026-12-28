package studio.conspect.cast.tv.live.moq

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ReturnPictureTest {
    @Test fun optionalPictureFollowsAnAudioFirstLeasePromotion() {
        val gate = studio.conspect.cast.tv.live.media.FeedGate(hasVideo = false, hasAudio = true)
        gate.begin(1)
        assertTrue(gate.admitVideo(1, 10_000, true))
        assertTrue(gate.admitAudio(1, 20_000))
        gate.offer(2)
        assertTrue(gate.admitAudio(2, 41_333))
        org.junit.Assert.assertEquals(1, gate.switched())
        assertFalse(gate.admitVideo(1, 50_000, true))
        assertFalse(gate.admitVideo(2, 10_000, true)) // IDR overlaps the old feed, so it cannot unlock the new one.
        assertFalse(gate.admitVideo(2, 50_000, false))
        assertTrue(gate.admitAudio(2, 62_666))
        assertTrue(gate.admitVideo(2, 70_000, true))
        assertTrue(gate.admitVideo(2, 90_000, false))
    }
    @Test fun optionalVideoFailureDoesNotRedialButRequiredVideoFailsBeforeSound() = kotlinx.coroutines.runBlocking {
        for (problem in listOf("missing", "bad avcC", "subscription")) {
            for (optional in listOf(true, false)) {
                val machine = studio.conspect.cast.tv.live.session.LegMachine(studio.conspect.cast.tv.live.session.TransportPolicy(
                    listOf(studio.conspect.cast.tv.live.session.Transport.MOQ)))
                machine.on(studio.conspect.cast.tv.live.session.LegEvent.Start)
                var soundStarted = false
                var redials = 0
                val failure = runCatching {
                    subscribeReturnTracks(optional, sound = {
                        soundStarted = true
                        machine.on(studio.conspect.cast.tv.live.session.LegEvent.Flowing(1))
                    }, picture = {
                        when (problem) {
                            "missing" -> error("video without avcC")
                            "bad avcC" -> studio.conspect.cast.tv.live.media.AvcConfig.parse(byteArrayOf(0))
                            else -> throw java.io.IOException("subscribe refused")
                        }
                    })
                }.exceptionOrNull()
                if (failure != null) redials++
                assertTrue("$problem required=${!optional}", (failure == null) == optional)
                assertTrue(soundStarted == optional)
                assertTrue(machine.state.sending == optional)
                assertTrue(redials == if (optional) 0 else 1)
            }
        }
    }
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
