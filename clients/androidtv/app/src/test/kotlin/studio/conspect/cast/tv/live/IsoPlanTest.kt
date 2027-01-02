package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.media.CameraCaps
import studio.conspect.cast.tv.live.media.EncoderCaps
import studio.conspect.cast.tv.live.media.IsoPlan
import studio.conspect.cast.tv.live.media.SlotPool

/** Lead (#1070, GL outline (c), correction 5, notes on 7b61bfee): the ISO's format and pools from the device. */
class IsoPlanTest {
    private val at30 = 33_333_333L
    private val back = CameraCaps("0", false, mapOf((3840 to 2160) to at30, (1920 to 1080) to at30, (1280 to 720) to at30), true)
    private val live = Triple(1920, 1080, 30)
    // A phone-class pair of hardware encoders (performance point 4096x2160 at 60 fps, rounded).
    private val hevc = EncoderCaps(true, 4, 2_160_000, 4096, 2160, 100_000_000)
    private val avc = EncoderCaps(false, 8, 2_160_000, 4096, 2160, 60_000_000)
    private val mb = 1L shl 20
    private fun size(p: IsoPlan?) = p?.let { it.format.width to it.format.height }

    /** Lead's numbers: 2160p RGBA ISO pool plus a 1080p live pool: about 213, 245 and 340 MB at 50, 100, 200 ms. */
    @Test fun at2160pTheIsoHasItsOwnPoolAndLiveAndPreviewShareALiveSizeOne() {
        val want = mapOf(50 to (3 to 214L), 100 to (4 to 245L), 200 to (7 to 340L))
        for ((ms, w) in want) {
            val p = IsoPlan.choose(back, listOf(hevc), live, 1024 * mb, measuredStallMs = ms)!!
            assertEquals(3840 to 2160, size(p))
            assertEquals("depth at $ms ms", w.first, p.isoDepth)
            assertEquals("MB at $ms ms", w.second, (p.poolBytes + mb / 2) / mb)
            assertEquals(listOf(SlotPool.ISO to (3840 to 2160), SlotPool.LIVE to (1920 to 1080)), p.pools.map { it.name to (it.w to it.h) })
            assertEquals(7, p.pools[1].slots)       // live, next live, preview: 2 each, plus 1 written
        }
    }

    @Test fun at1080pOnePoolHoldsEverything() {
        val p = IsoPlan.choose(back, listOf(hevc), live, 400 * mb)!!
        assertEquals(1920 to 1080, size(p))
        assertEquals(listOf(SlotPool.MAIN), p.pools.map { it.name })
        assertEquals(24, p.poolSlots); assertEquals(16, p.isoDepth); assertEquals(500, p.coversMs)
    }

    @Test fun withoutAMeasurementTheCautiousRuleStaysAndTheTrialMeasures2160p() {
        assertEquals(1920 to 1080, size(IsoPlan.choose(back, listOf(hevc), live, 512 * mb)))   // 625 MB at 2160p
        val t = IsoPlan.trial(back, listOf(hevc), live, 512 * mb)!!
        assertEquals(3840 to 2160, size(t))
        assertTrue(t.poolBytes <= 512 * mb)
        assertEquals(12, t.isoDepth)               // (12 + 2) x 31.6 MB + 7 x 7.9 MB = 498 MB; depth 13 would be 530
        assertEquals(3840 to 2160, size(IsoPlan.choose(back, listOf(hevc), live, 512 * mb, measuredStallMs = 100)))
        assertEquals(1280 to 720, size(IsoPlan.trial(back, listOf(hevc), live, 64 * mb)))
        assertNull(IsoPlan.trial(back, listOf(hevc), live, 16 * mb))
        assertEquals(1920 to 1080, size(IsoPlan.trial(back, listOf(hevc), live, 512 * mb, maxHeight = IsoPlan.IN_DOUBT_MAX_HEIGHT)))
    }

    @Test fun theBudgetRespectsTheThresholdAndAReserveAndLowMemoryGivesNothing() {
        assertEquals(1L shl 30, IsoPlan.budgetFrom(6000 * mb, 300 * mb, lowMemory = false))
        assertEquals(688 * mb, IsoPlan.budgetFrom(1500 * mb, 300 * mb, lowMemory = false))   // 1500 - 300 - 512
        assertEquals(0L, IsoPlan.budgetFrom(700 * mb, 300 * mb, lowMemory = false))
        assertEquals(0L, IsoPlan.budgetFrom(6000 * mb, 300 * mb, lowMemory = true))
        assertTrue(IsoPlan.stillSafe(900 * mb, 300 * mb, false))
        assertFalse(IsoPlan.stillSafe(700 * mb, 300 * mb, false))
        assertFalse(IsoPlan.stillSafe(9000 * mb, 300 * mb, true))
        assertEquals(400 * mb, IsoPlan.afterTrim(800 * mb, 15))
        assertEquals(600 * mb, IsoPlan.afterTrim(800 * mb, 10))
        assertEquals(800 * mb, IsoPlan.afterTrim(800 * mb, 5))
    }

    @Test fun theEncoderMustCarryTheIsoWithTheLiveAlongside() {
        val l720 = Triple(1280, 720, 30)
        assertNull(hevc.copy(maxInstances = 1).bitrateFor(3840, 2160, 30, l720))
        // 4K30 needs 240 x 135 x 30 = 972000 blocks/s, live 720p30 108000: 1080000 fits 1224000, not 1000000.
        assertEquals(100_000_000, hevc.copy(maxMacroblocksPerSecond = 1_224_000).bitrateFor(3840, 2160, 30, l720))
        assertNull(hevc.copy(maxMacroblocksPerSecond = 1_000_000).bitrateFor(3840, 2160, 30, l720))
        assertEquals(100_000_000, hevc.copy(maxMacroblocksPerSecond = 0).bitrateFor(3840, 2160, 30, l720))
        val p = IsoPlan.choose(back, listOf(hevc.copy(maxInstances = 1), avc), live, 1024 * mb, measuredStallMs = 100)!!
        assertEquals(false, p.format.hevc); assertEquals(60_000_000, p.format.videoBps)
    }

    @Test fun aMinimumFrameDurationJustOverOneThirtiethCounts() {
        val cam = back.copy(minFrameNs = mapOf((3840 to 2160) to 33_333_334L, (1920 to 1080) to 33_666_000L, (1280 to 720) to 33_700_000L))
        assertEquals(setOf(3840 to 2160, 1920 to 1080), cam.sizesAt(30))
        val slow = back.copy(minFrameNs = back.minFrameNs + ((3840 to 2160) to 66_666_666L))
        assertEquals(1920 to 1080, size(IsoPlan.choose(slow, listOf(hevc), live, 1024 * mb, measuredStallMs = 100)))
        assertNull(IsoPlan.choose(back.copy(minFrameNs = emptyMap()), listOf(hevc), live, 1024 * mb))
    }
}
