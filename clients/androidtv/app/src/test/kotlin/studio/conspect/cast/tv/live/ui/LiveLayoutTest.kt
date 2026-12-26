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

    /** Run 775f24d0, font 2.0 landscape: labels cut in half. A row holds the 48 dp box and its label line, or the
     *  controls go to three columns; Stop (index 2) is always in the middle of a row. */
    @Test fun largeTextLandscapeReservesTheLabelLineOrGoesToThreeColumns() {
        for (avail in 120..400 step 7) for (line in listOf(16, 20, 26, 33)) {
            val p = LiveLayout.sidePlan(availHdp = avail, panelWdp = 300, n = 5, labelLineDp = line)
            val rows = LiveLayout.sideRows(5, p.cols)
            assertEquals(p.rows, rows.size)
            assertTrue(p.boxDp >= 48)
            val stopRow = rows.first { 2 in it }
            assertEquals("Stop central in $rows", stopRow.size / 2, stopRow.indexOf(2))
            if (p.cols > 1 && avail / p.rows >= 48 + line + 8) assertTrue("label fits at avail=$avail line=$line", p.labelHdp >= line)
        }
        assertEquals(3, LiveLayout.sidePlan(availHdp = 200, panelWdp = 300, n = 5, labelLineDp = 33).cols)
        assertEquals(listOf(listOf(0, 2, 1), listOf(3, 4)), LiveLayout.sideRows(5, 3))
    }

    /** Run 775f24d0: "Hold to stop live" in a ~122 dp cell with a ~31 dp label line (font 2.0): two smaller lines. */
    @Test fun aLongLabelTakesTwoSmallerLinesRatherThanBeingCut() {
        val measure = { s: String, px: Float -> s.length * px * 0.55f }   // a plain sans: ~0.55 em per character
        val p = LiveLayout.labelPlan("Hold to stop live", widthPx = 122f * 2.625f, heightPx = 31f * 2.625f,
            wantedPx = 26f * 2.625f, minPx = 9f * 2.625f, maxLines = 2, lineFactor = 1.17f, measure = measure)
        assertTrue(p.fits); assertEquals(2, p.lines)
        assertTrue(p.lines * p.px * 1.17f <= 31f * 2.625f)
        val short = LiveLayout.labelPlan("Switch", 122f * 2.625f, 31f * 2.625f, 26f * 2.625f, 9f * 2.625f, 2, 1.17f, measure)
        assertEquals(1, short.lines); assertEquals(26f * 2.625f, short.px, 0.01f)
        org.junit.Assert.assertFalse(LiveLayout.labelPlan("Hold to stop live", 20f, 10f, 30f, 9f, 2, 1.17f, measure).fits)
    }

    /** Lead: never under the 13 dp floor. At font 2.0 on a 1080x2400 phone in landscape (panel ~384 dp, three
     *  columns: cells ~122 dp, rows ~150 dp), every label fits at the floor, in full or in its short form. */
    @Test fun atFontTwoEveryLabelFitsAtTheFloorInFullOrShort() {
        val d = 2.625f
        val measure = { t: String, px: Float -> t.length * px * 0.58f }   // bold sans, a little wide
        val p = LiveLayout.sidePlan(availHdp = 260, panelWdp = 368, n = 5, labelLineDp = 36)
        val room = (p.cellWdp - 10) * d
        val floor = LiveLayout.LABEL_FLOOR_DP * d
        for (label in listOf("ISO needs the camera", "Record ISO", "Mic muted", "Hold to stop live", "Return off", "No return", "Switch")) {
            val full = LiveLayout.labelPlan(label, room, p.labelHdp * d, 26f * d, floor, 2, 1.17f, measure)
            val ok = full.fits || LiveLayout.shortLabel(label)?.let { LiveLayout.labelPlan(it, room, p.labelHdp * d, 26f * d, floor, 2, 1.17f, measure).fits } == true
            assertTrue("'$label' at the floor in $p", ok)
            assertTrue(full.px >= floor)
        }
    }

    /** The Switch button's reasons (#1070) fit at the floor at font 2.0 too, in full or short. */
    @Test fun theSwitchReasonsFitAtTheFloor() {
        val d = 2.625f
        val measure = { t: String, px: Float -> t.length * px * 0.58f }
        val p = LiveLayout.sidePlan(availHdp = 260, panelWdp = 368, n = 5, labelLineDp = 36)
        val room = (p.cellWdp - 10) * d
        val floor = LiveLayout.LABEL_FLOOR_DP * d
        for (label in listOf(LiveScreenModel.NOT_DURING_ISO, LiveScreenModel.ONE_CAMERA, LiveScreenModel.SWITCHING)) {
            val full = LiveLayout.labelPlan(label, room, p.labelHdp * d, 26f * d, floor, 2, 1.17f, measure)
            val ok = full.fits || LiveLayout.shortLabel(label)?.let { LiveLayout.labelPlan(it, room, p.labelHdp * d, 26f * d, floor, 2, 1.17f, measure).fits } == true
            assertTrue("'$label' at the floor in $p", ok)
        }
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
