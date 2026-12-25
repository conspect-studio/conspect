package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

/** Lead (#1070): at a renewal the sound splices at the matching unit, no gap and no repeat, independent of video. */
class FeedGateSpliceTest {
    private val au = 21_333L

    private fun live(): FeedGate = FeedGate(hasVideo = true).apply {
        begin(1)
        assertTrue(admitVideo(1, 0, true))
        for (i in 0..10) assertTrue(admitAudio(1, i * au))
    }

    /** Every pts fed, in order: the stream a listener hears. */
    private fun fed(g: FeedGate, feed: Int, pts: Long, out: MutableList<Long>) { g.audio(feed, pts, pts).forEach { out += it as Long } }

    @Test fun newLegAheadIsHeldUntilTheOldOneReachesItThenContinuesWithoutGapOrRepeat() {
        val g = live(); val heard = ArrayList<Long>()
        g.offer(2)
        // The new leg joins 5 units ahead of what the old leg is playing.
        for (i in 16..20) fed(g, 2, i * au, heard)
        assertTrue("held, not played yet", heard.isEmpty())
        for (i in 11..15) fed(g, 1, i * au, heard)
        for (i in 21..23) fed(g, 2, i * au, heard)
        fed(g, 1, 16 * au, heard) // the old leg's late copy is not played twice
        assertEquals((11..23).map { it * au }, heard)
        assertEquals(1, g.audioSplices)
        assertEquals(0L, g.renewalGapUs)
    }

    @Test fun newLegBehindDropsWhatWasAlreadyHeardAndSplicesAtTheNextUnit() {
        val g = live(); val heard = ArrayList<Long>()
        g.offer(2)
        for (i in 7..10) fed(g, 2, i * au, heard)   // already heard from the old leg
        fed(g, 2, 11 * au, heard)
        fed(g, 1, 11 * au, heard)                   // old leg's copy of the same unit: not repeated
        fed(g, 1, 12 * au, heard)                   // old leg after the switch: ignored
        fed(g, 2, 12 * au, heard)
        assertEquals(listOf(11 * au, 12 * au), heard)
        assertEquals(1, g.audioSplices)
    }

    @Test fun soundSwitchesWithoutWaitingForTheKeyframeAndTheOldLegRetiresWhenBothHaveSwitched() {
        val g = live(); val heard = ArrayList<Long>()
        g.offer(2)
        fed(g, 2, 11 * au, heard)
        assertEquals(listOf(11 * au), heard)
        assertNull("picture still on the old leg", g.switched())
        assertTrue(g.admitVideo(1, 100_000, false))
        assertFalse(g.admitVideo(2, 133_333, false))
        assertTrue(g.admitVideo(2, 166_666, true))
        assertEquals(1, g.switched())
        assertEquals(2, g.active)
        assertFalse(g.admitVideo(1, 200_000, false))
    }

    @Test fun anOldLegThatEndsBeforeTheOverlapIsAForcedSwitchWithTheGapCounted() {
        val g = live(); val heard = ArrayList<Long>()
        g.offer(2)
        for (i in 20..22) fed(g, 2, i * au, heard)
        g.forceSwitch().forEach { heard += it as Long }
        assertEquals((20..22).map { it * au }, heard)
        assertEquals(1, g.forcedSwitches)
        assertEquals(20 * au - 10 * au - au, g.renewalGapUs)
        assertEquals(1, g.switched())
        assertFalse("picture waits for the new keyframe", g.admitVideo(2, 900_000, false))
        assertTrue(g.admitVideo(2, 933_333, true))
    }

    @Test fun theHoldBufferIsBounded() {
        val g = FeedGate(hasVideo = false, bufferUs = 10 * au).apply { begin(1); admitAudio(1, 0) }
        g.offer(2)
        for (i in 50..100) g.audio(2, i * au, i)
        g.forceSwitch().let { assertTrue(it.size <= 11) }
    }

    @Test fun aFailedPendingLegLeavesTheOldOneComplete() {
        val g = live(); val heard = ArrayList<Long>()
        g.offer(2)
        for (i in 14..16) fed(g, 2, i * au, heard)
        g.dropPending(2)
        for (i in 11..16) fed(g, 1, i * au, heard)
        assertEquals((11..16).map { it * au }, heard)
        assertEquals(1, g.active)
    }
}
