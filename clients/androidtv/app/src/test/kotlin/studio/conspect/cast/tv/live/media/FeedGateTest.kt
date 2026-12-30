package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class FeedGateTest {
    @Test fun detachRetiresOnceAfterSoundSwitchesAndLatePictureDoesNotHoldSound() {
        val gate = FeedGate(hasVideo = true)
        gate.begin(1)
        assertTrue(gate.admitVideo(1, 0, true))
        assertTrue(gate.admitAudio(1, 0))
        gate.offer(2)
        assertTrue(gate.admitAudio(2, 21_333))
        assertNull(gate.switched())
        gate.setVideoExpected(false)
        assertEquals(1, gate.switched())
        assertNull(gate.switched())
        assertFalse(gate.admitVideo(2, 22_000, true))
        gate.setVideoExpected(true)
        assertTrue(gate.admitAudio(2, 42_666))
        assertFalse(gate.admitVideo(2, 43_000, false))
        assertTrue(gate.admitVideo(2, 44_000, true))
    }

    @Test fun startsAtKeyframeAndHoldsAudioUntilPicture() {
        val g = FeedGate(hasVideo = true)
        g.begin(1)
        assertFalse(g.admitAudio(1, 0))
        assertFalse(g.admitVideo(1, 0, key = false))
        assertTrue(g.admitVideo(1, 33_333, key = true))
        assertTrue(g.admitAudio(1, 21_333))
        assertTrue(g.admitVideo(1, 66_666, key = false))
        assertFalse("duplicate", g.admitVideo(1, 66_666, key = false))
    }

    @Test fun renewalSwitchesAtNextKeyframeAndRetiresOldFeedOnce() {
        val g = FeedGate(hasVideo = true)
        g.begin(1)
        g.admitVideo(1, 0, true)
        g.admitVideo(1, 1_000_000, false)
        g.offer(2)
        assertFalse("pending delta ignored", g.admitVideo(2, 1_033_333, false))
        assertTrue(g.admitVideo(1, 1_033_333, false))
        assertFalse("pending keyframe at or before last fed is not a switch", g.admitVideo(2, 1_033_333, true))
        assertNull(g.switched())
        assertTrue(g.admitVideo(2, 2_000_000, true))
        // Picture switched; sound switches on its own matching unit (FeedGate splice), then the old feed retires.
        assertNull("sound not yet switched", g.switched())
        assertTrue(g.admitAudio(1, 0)); assertTrue(g.admitAudio(2, 21_333))
        assertEquals(2, g.active)
        assertEquals(1, g.switched()); assertNull(g.switched())
        assertFalse("old feed ignored after switch", g.admitVideo(1, 2_033_333, false))
        assertFalse(g.admitAudio(1, 2_100_000))
        assertTrue(g.admitAudio(2, 42_666))
    }

    @Test fun aRebuiltVideoDecoderWaitsForAKeyframeWhileSoundGoesOn() {
        val g = FeedGate(hasVideo = true)
        g.begin(1)
        assertTrue(g.admitVideo(1, 0, key = true)); assertTrue(g.admitAudio(1, 10))
        g.resyncVideo()
        assertFalse(g.admitVideo(1, 33_000, key = false))
        assertTrue(g.admitAudio(1, 20_000)) // the sound never pauses for a picture fault
        assertTrue(g.admitVideo(1, 66_000, key = true))
        assertFalse(g.admitVideo(1, 66_000, key = false)) // still monotonic: not reset by a video-only resync
        // A full resync still holds audio until the picture.
        g.resync()
        assertFalse(g.admitAudio(1, 30_000))
    }

    @Test fun audioOnlyReturnSwitchesOnAudio() {
        val g = FeedGate(hasVideo = false)
        g.begin(1)
        assertTrue(g.admitAudio(1, 0))
        assertTrue(g.admitAudio(1, 21_333))
        g.offer(2)
        assertFalse(g.admitAudio(2, 21_333))
        assertTrue(g.admitAudio(2, 42_666))
        assertEquals(1, g.switched())
    }

    @Test fun failedRenewalKeepsActiveAndResyncWaitsForKeyframe() {
        val g = FeedGate(hasVideo = true)
        g.begin(1); g.admitVideo(1, 0, true)
        g.offer(2); g.dropPending(2)
        assertFalse(g.admitVideo(2, 5_000_000, true))
        assertEquals(1, g.active)
        g.resync()
        assertFalse(g.admitVideo(1, 100, false))
        assertTrue(g.admitVideo(1, 200, true))
    }
}
