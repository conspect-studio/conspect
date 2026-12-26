package studio.conspect.cast.tv.live.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead, run 51862616491: the preview was stretched (square in portrait, 7:1 in landscape), Go live was cut flat, and
 *  labels broke inside words at font scale 2.0. */
class LiveLayoutTest {
    private fun aspect(f: LiveLayout.PreviewFit) = f.shownW / f.shownH

    @Test fun portraitPhoneShowsAnUpright9by16PictureWithBarsNeverStretched() {
        // A phone sensor at 90°, 1280x720 buffer. A tall panel (1080x2000): full width, bars above and below.
        val f = LiveLayout.previewFit(1080, 2000, 1280, 720, 90, 0)
        assertEquals(720f / 1280f, aspect(f), 0.001f)
        assertEquals(1080f, f.shownW, 0.5f)
        assertEquals(1920f, f.shownH, 0.5f)
        assertEquals(0f, f.rotateDeg, 0f)
        // The unstretch: the texture's natural fill is the whole view; it is scaled to the picture's box.
        assertEquals(1f, f.sx, 0.001f); assertEquals(1920f / 2000f, f.sy, 0.001f)
        // The run's panel (about 1080x1500, wider than 9:16): full height, bars at the sides, never stretched.
        val g = LiveLayout.previewFit(1080, 1500, 1280, 720, 90, 0)
        assertEquals(1500f, g.shownH, 0.5f); assertEquals(843.75f, g.shownW, 0.5f)
    }

    @Test fun landscapeShows16by9TurnedBackForTheDisplay() {
        for (d in listOf(90, 270)) {
            val f = LiveLayout.previewFit(2000, 600, 1280, 720, 90, d)
            assertEquals(1280f / 720f, aspect(f), 0.001f)
            assertEquals(600f, f.shownH, 0.5f)        // full height, bars at the sides
            assertEquals(if (d == 90) 270f else 90f, f.rotateDeg, 0f)
            // Before the quarter turn the box is the shown one with its sides swapped.
            assertEquals(f.shownH / 2000f, f.sx, 0.001f); assertEquals(f.shownW / 600f, f.sy, 0.001f)
        }
    }

    @Test fun anyViewSizeKeepsTheAspect() {
        for ((w, h) in listOf(100 to 1000, 1000 to 100, 777 to 777, 2560 to 1600)) for (d in listOf(0, 90, 180, 270)) {
            val f = LiveLayout.previewFit(w, h, 1280, 720, 90, d)
            val want = if (d % 180 == 0) 720f / 1280f else 1280f / 720f
            assertEquals("$w x $h at $d", want, aspect(f), 0.001f)
            assertTrue(f.shownW <= w + 0.5f && f.shownH <= h + 0.5f)
        }
    }

    @Test fun goLiveFitsItsSlotAndStaysRound() {
        // 5 slots across 360 dp (a small phone): 72 dp each; Go live may not be wider than its slot.
        val s = LiveLayout.slotSizes(72, side = false)
        assertTrue(s.primary <= 66)
        assertTrue(s.control < s.primary)
        assertEquals(84, LiveLayout.slotSizes(120, side = false).primary)
        assertTrue(LiveLayout.slotSizes(120, side = true).primary <= 64)
    }

    @Test fun aLabelNeverBreaksInsideAWord() {
        val measure = { w: String, size: Float -> w.length * size * 0.55f }
        val size = LiveLayout.wordFitSize("Record ISO", 60f, 26f, 12f, measure)
        assertTrue("every word fits: $size", "Record".length * size * 0.55f <= 60f)
        assertEquals(26f, LiveLayout.wordFitSize("Mic on", 200f, 26f, 12f, measure), 0f)
    }

    @Test fun aLabelNeverDrawsOutsideItsSlot() {
        // 10 px per character at size 20 (linear in size). Room 60 px, at most 3 lines.
        val m = { w: String, sz: Float -> w.length * sz / 2 }
        val px = LiveLayout.labelFitSize("Hold to stop live", 60f, 20f, 8f, 3, m)
        // Every word fits, and greedy wrapping needs <= 3 lines at that size.
        assertTrue("stop".length * px / 2 <= 60f)
        assertTrue(px < 20f)
        assertEquals(20f, LiveLayout.labelFitSize("Mic on", 60f, 20f, 8f, 3, m), 0f)
        // A single long word shrinks until it fits the line.
        val long = LiveLayout.labelFitSize("Microphone", 60f, 20f, 8f, 3, m)
        assertTrue("Microphone".length * long / 2 <= 60f)
    }

    /** Lead, run 51904479070: a 1080x2400 phone in landscape (~411 dp tall) piled the five controls up. */
    @Test fun landscapePhoneControlsAreFullTargetsInTwoColumnsWithStopAloneInTheMiddle() {
        val p = LiveLayout.sidePlan(availHdp = 260, panelWdp = 300, n = 5)
        assertEquals(2, p.cols); assertEquals(3, p.rows)
        assertTrue(p.boxDp >= 48)
        assertTrue("rows fit the height", p.rows * p.rowDp <= 260)
        assertTrue("a box fits its row", p.boxDp <= p.rowDp)
        assertEquals(listOf(listOf(0, 1), listOf(2), listOf(3, 4)), LiveLayout.sideRows(5, 2))
    }

    @Test fun aTallSidePanelKeepsOneColumn() {
        val p = LiveLayout.sidePlan(availHdp = 600, panelWdp = 300, n = 5)
        assertEquals(1, p.cols); assertEquals(5, p.rows)
        assertTrue(p.boxDp in 48..64 && p.rows * p.rowDp <= 600)
        assertEquals((0 until 5).map { listOf(it) }, LiveLayout.sideRows(5, 1))
    }

    @Test fun theSidePanelTakesWhatTheSixteenByNinePictureLeaves() {
        // 2400x1080 at 420 dpi: 914x411 dp. The picture at full height is 730 dp wide; the panel gets the rest.
        assertEquals(184.coerceAtLeast(200), LiveLayout.sideWidthDp(914, 411, 200))
        assertEquals(1280 * 42 / 100, LiveLayout.sideWidthDp(1280, 300, 200))
        assertTrue(LiveLayout.sideWidthDp(1280, 800, 200) >= 200)
    }
}
