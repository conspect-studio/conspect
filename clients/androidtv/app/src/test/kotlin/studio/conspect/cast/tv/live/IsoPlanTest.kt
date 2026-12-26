package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.media.CameraCaps
import studio.conspect.cast.tv.live.media.EncoderCaps
import studio.conspect.cast.tv.live.media.FrameQueues
import studio.conspect.cast.tv.live.media.IsoPlan

/** Lead (#1070, GL outline (c), correction 5): the ISO's format and queue depth from the device's capabilities. */
class IsoPlanTest {
    private val at30 = 33_333_333L
    private val back = CameraCaps("0", false, mapOf((3840 to 2160) to at30, (1920 to 1080) to at30, (1280 to 720) to at30), true)
    private val live = Triple(1280, 720, 30)
    // A phone-class pair of hardware encoders (performance point 4096x2160 at 30 fps, rounded up).
    private val hevc = EncoderCaps(true, 4, 1_224_000, 4096, 2160, 100_000_000)
    private val avc = EncoderCaps(false, 8, 1_224_000, 4096, 2160, 60_000_000)
    private val gb = 1L shl 30

    @Test fun unmeasuredStallsGetA500msQueueAndTheBudgetDecidesTheSize() {
        // 500 ms at 30 fps: 15 frames plus the one drawn, depth 16; (16+1) + 3 x (1+1) + 1 = 24 slots.
        val p = IsoPlan.choose(back, listOf(hevc, avc), live, gpuBudgetBytes = gb)!!
        assertEquals(16, p.isoDepth); assertEquals(24, p.poolSlots); assertEquals(500, p.coversMs)
        assertEquals(3840 to 2160, p.format.width to p.format.height)   // 24 x 33 MB = 796 MB fits 1 GB
        assertEquals(true, p.format.hevc)
        // With 256 MB, the same depth at 2160p does not fit, but 1080p does (24 x 8.3 MB = 199 MB): deeper beats bigger.
        val q = IsoPlan.choose(back, listOf(hevc, avc), live, gpuBudgetBytes = 256L shl 20)!!
        assertEquals(1920 to 1080, q.format.width to q.format.height)
        assertEquals(16, q.isoDepth)
    }

    @Test fun aMeasuredStallSetsTheDepthAndNeverBelowTwo() {
        assertEquals(2, IsoPlan.depthFor(0, 30))
        assertEquals(4, IsoPlan.depthFor(100, 30))     // 3 frames plus the one being drawn
        // A measured 100 ms: depth 4, 12 slots; 12 x 33 MB = 398 MB fits 512 MB at 2160p, where 500 ms would not.
        val p = IsoPlan.choose(back, listOf(hevc), live, gpuBudgetBytes = 512L shl 20, measuredStallMs = 100)!!
        assertEquals(3840 to 2160, p.format.width to p.format.height)
        assertEquals(12, p.poolSlots); assertEquals(100, p.coversMs)
        assertEquals(1920 to 1080, IsoPlan.choose(back, listOf(hevc), live, gpuBudgetBytes = 512L shl 20)!!.let { it.format.width to it.format.height })
    }

    @Test fun theEncoderMustCarryTheIsoWithTheLiveAlongside() {
        val one = hevc.copy(maxInstances = 1)
        assertNull(one.bitrateFor(3840, 2160, 30, live))
        // 4K30 needs 240 x 135 x 30 = 972000 blocks/s, live 720p30 108000: 1080000 within 1224000, not within 1000000.
        assertEquals(100_000_000, hevc.bitrateFor(3840, 2160, 30, live))
        assertNull(hevc.copy(maxMacroblocksPerSecond = 1_000_000).bitrateFor(3840, 2160, 30, live))
        // No performance points published: taken on trust (the stored trial decides).
        assertEquals(100_000_000, hevc.copy(maxMacroblocksPerSecond = 0).bitrateFor(3840, 2160, 30, live))
        // The fallback is AVC at 2160p when HEVC cannot, at the board rate 60 Mb/s.
        val p = IsoPlan.choose(back, listOf(hevc.copy(maxInstances = 1), avc), live, gpuBudgetBytes = gb)!!
        assertEquals(false, p.format.hevc); assertEquals(60_000_000, p.format.videoBps)
    }

    @Test fun aCameraThatCannotGive30fpsAtASizeIsNotOfferedIt() {
        val slow = back.copy(minFrameNs = back.minFrameNs + ((3840 to 2160) to 66_666_666L))
        val p = IsoPlan.choose(slow, listOf(hevc), live, gpuBudgetBytes = gb)!!
        assertEquals(1920 to 1080, p.format.width to p.format.height)
        assertNull(IsoPlan.choose(back.copy(minFrameNs = emptyMap()), listOf(hevc), live, gpuBudgetBytes = gb))
        assertEquals(FrameQueues.needed(listOf(1, 1, 1, 16)), IsoPlan.choose(back, listOf(hevc), live, gb)!!.poolSlots)
    }

    /** Lead: a camera that reports 33 333 334 ns (or up to 1 % more) for 30 fps still gives 30. */
    @Test fun aMinimumFrameDurationJustOverOneThirtiethCounts() {
        val cam = back.copy(minFrameNs = mapOf((3840 to 2160) to 33_333_334L, (1920 to 1080) to 33_666_000L, (1280 to 720) to 33_700_000L))
        assertEquals(setOf(3840 to 2160, 1920 to 1080), cam.sizesAt(30))
    }

    /**
     * Lead: without a measurement 2160p never fits, so the trial runs there with the depth that fits, and its
     * measured stall decides later takes.
     */
    @Test fun theTrialRunsAt2160pWithTheDepthThatFitsAndItsMeasurementDecides() {
        val budget = 512L shl 20
        assertEquals(1920, IsoPlan.choose(back, listOf(hevc), live, budget)!!.format.width)
        val t = IsoPlan.trial(back, listOf(hevc), live, budget)!!
        assertEquals(3840 to 2160, t.format.width to t.format.height)
        assertEquals(8, t.isoDepth)                    // 512 MB / 33.2 MB = 16 slots; 16 - 7 others - 1 written
        assertTrue(t.poolBytes <= budget)
        assertEquals(3840, IsoPlan.choose(back, listOf(hevc), live, budget, measuredStallMs = 100)!!.format.width)
        assertEquals(1280, IsoPlan.trial(back, listOf(hevc), live, 64L shl 20)!!.format.width)  // 18 x 3.7 MB at 720p
        assertNull(IsoPlan.trial(back, listOf(hevc), live, 32L shl 20))
    }

    @Test fun theBudgetIsAShareOfFreeMemoryAndATrimLowersOnlyTheNext() {
        assertEquals(1L shl 30, IsoPlan.budgetFrom(6L shl 30, lowRam = false))
        assertEquals(500L shl 20, IsoPlan.budgetFrom(2000L shl 20, lowRam = false))
        assertEquals(250L shl 20, IsoPlan.budgetFrom(2000L shl 20, lowRam = true))
        assertEquals(400L shl 20, IsoPlan.afterTrim(800L shl 20, 15))
        assertEquals(600L shl 20, IsoPlan.afterTrim(800L shl 20, 10))
        assertEquals(800L shl 20, IsoPlan.afterTrim(800L shl 20, 5))
    }
}
