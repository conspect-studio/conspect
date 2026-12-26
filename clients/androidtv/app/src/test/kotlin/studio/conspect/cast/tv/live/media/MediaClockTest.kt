package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class MediaClockTest {
    @Test fun bothClockDomainsMapToOneTimeline() {
        val clock = PublishClock(originMonoNs = 10_000_000_000L, bootMinusMonoNs = 3_000_000_000L)
        assertEquals(33_333L, clock.toUs(10_033_333_000L, PublishClock.Domain.MONOTONIC))
        // Same instant expressed on CLOCK_BOOTTIME.
        assertEquals(33_333L, clock.toUs(13_033_333_000L, PublishClock.Domain.BOOTTIME))
        assertEquals(-1L, clock.toUs(9_999_999_999L, PublishClock.Domain.MONOTONIC))
    }

    @Test fun trackStampsAreStrictlyIncreasingAndCountJumps() {
        val track = PublishClock(0, 0).Track()
        assertNull(track.stamp(-5))
        assertEquals(0L, track.stamp(0))
        assertEquals(1L, track.stamp(0))
        assertEquals(2L, track.stamp(1))
        assertEquals(2L, track.nudged)
        assertEquals(40_000L, track.stamp(40_000))
        assertEquals(0L, track.jumps)
        assertEquals(5_040_001L, track.stamp(5_040_001))
        assertEquals(1L, track.jumps)
    }

    @Test fun audioStampsAreSampleExactUntilDriftExceedsLimit() {
        val a = AudioStamps(48_000)
        assertEquals(1_000_000L, a.stampFor(0, 1_000_000))
        // 1024 frames later, observed with 5 ms jitter: stays on the sample grid.
        assertEquals(1_021_333L, a.stampFor(1024, 1_026_000))
        assertEquals(0L, a.reanchors)
        // A 50 ms gap (dropped reads) re-anchors to the observation.
        assertEquals(1_100_000L, a.stampFor(2048, 1_100_000))
        assertEquals(1L, a.reanchors)
    }

    @Test fun playbackClockHoldsLatencyAndFollowsAudioGently() {
        val c = PlaybackClock(latencyUs = 100_000)
        assertFalse(c.anchored)
        c.anchor(mediaUs = 2_000_000, nowNs = 50_000_000_000L)
        assertEquals(50_100_000_000L, c.renderAtNs(2_000_000))
        assertEquals(50_133_333_000L, c.renderAtNs(2_033_333))
        assertEquals(2_000_000L, c.mediaNowUs(50_100_000_000L))
        // Audio says media 2_000_000 was heard 200 ms later than video planned: correction capped at 50 ms.
        c.followAudio(2_000_000, 50_300_000_000L)
        assertEquals(50_150_000_000L, c.renderAtNs(2_000_000))
        c.reset()
        assertFalse(c.anchored)
    }

    @Test fun lateFramesAreDropped() {
        assertEquals(FrameAction.RENDER, videoAction(renderAtNs = 1_000, nowNs = 0))
        assertEquals(FrameAction.RENDER, videoAction(renderAtNs = 0, nowNs = 40_000_000))
        assertEquals(FrameAction.DROP, videoAction(renderAtNs = 0, nowNs = 40_000_001))
    }
}
