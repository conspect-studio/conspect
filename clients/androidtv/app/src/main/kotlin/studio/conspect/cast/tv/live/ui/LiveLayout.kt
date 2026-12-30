package studio.conspect.cast.tv.live.ui

/**
 * Pure layout arithmetic for the live screen (lead, run 51862616491 against boards r4-04/05/07). No Android types, so
 * every case is a JVM test.
 */
internal object LiveLayout {
    /**
     * How the camera's preview texture must be transformed in its view so the picture keeps its aspect at every size
     * and rotation, upright, with bars where needed, and shows the same field as the sent frame.
     *
     * A TextureView stretches the camera buffer ([bufW]x[bufH], landscape in sensor terms) over the whole view, already
     * turned upright for the device's natural orientation by [sensorDeg]. The result is: scale (about the view's
     * centre) by [sx],[sy] to undo the stretch, then rotate by [rotateDeg] for the display's rotation, giving a picture
     * of [shownW]x[shownH] centred in the view.
     */
    data class PreviewFit(val sx: Float, val sy: Float, val rotateDeg: Float, val shownW: Float, val shownH: Float)

    /**
     * The general form (lead, run 51873903508: the landscape preview lay on its side). [textureDeg] is the clockwise
     * turn the SurfaceTexture already applies to the buffer (read from its transform matrix with [textureTurn]: the
     * sensor orientation on most devices, but some Android versions fold the display rotation in); [uprightDeg] is the
     * clockwise turn that makes the buffer upright in the view as it is now. The rest is turned here.
     */
    fun previewFitFor(viewW: Int, viewH: Int, bufW: Int, bufH: Int, textureDeg: Int, uprightDeg: Int,
                      textureMirrored: Boolean = false): PreviewFit {
        val t = ((textureDeg % 360) + 360) % 360
        val u = ((uprightDeg % 360) + 360) % 360
        val quarter = u % 180 == 90
        val aspect = if (quarter) bufH.toFloat() / bufW else bufW.toFloat() / bufH
        val vw = viewW.toFloat(); val vh = viewH.toFloat()
        val (shownW, shownH) = if (vw / vh > aspect) vh * aspect to vh else vw to vw / aspect
        // A mirrored texture flips the buffer before its turn (lead, run 51973343466: the front preview was upside
        // down). The view's turn r and its flip ([flipPreview], applied after r) must give the upright picture,
        // mirrored for the front camera: Flip^f R(r) R(t) Flip = Flip^front R(u). Since R(a) Flip = Flip R(-a), with
        // the texture's own flip that is r = -u - t; without it r = u - t (checked for every case in PreviewTurnTest).
        val r = ((if (textureMirrored) -u - t else u - t) % 360 + 360) % 360
        val sideways = r == 90 || r == 270
        val preW = if (sideways) shownH else shownW
        val preH = if (sideways) shownW else shownH
        return PreviewFit(preW / vw, preH / vh, r.toFloat(), shownW, shownH)
    }

    /**
     * The clockwise quarter turn in a SurfaceTexture transform matrix (column-major 4x4 from getTransformMatrix):
     * GLConsumer::computeTransformMatrix gives m0,m1,m4,m5 of (1,0,0,-1) for none, (0,-1,-1,0) for 90, (-1,0,0,1) for
     * 180 and (0,1,1,0) for 270, times any crop scale. Mirroring is not expected (un-mirrored back camera).
     */
    fun textureTurn(m: FloatArray): Int = if (textureMirrored(m)) plainTurn(floatArrayOf(-m[0], m[1], 0f, 0f, -m[4], m[5]))
        else plainTurn(m)

    /**
     * The texture is shown mirrored (a front camera's buffers usually carry FLIP_H): every un-mirrored turn above
     * has a determinant m0*m5 - m1*m4 of -1 (GL's flipped t axis); one flip more makes it +1.
     */
    fun textureMirrored(m: FloatArray): Boolean = m[0] * m[5] - m[1] * m[4] > 0f

    /**
     * Lead (#1070): the front camera's preview is a mirror, like a selfie; the back camera's never is. The extra
     * horizontal flip the view needs, from what the texture already does. The sent picture is never mirrored.
     */
    fun flipPreview(front: Boolean, textureMirrored: Boolean): Boolean = front != textureMirrored

    private fun plainTurn(m: FloatArray): Int = if (kotlin.math.abs(m[0]) >= kotlin.math.abs(m[1])) {
        if (m[0] > 0) 0 else 180
    } else if (m[1] < 0) 90 else 270

    fun previewFit(viewW: Int, viewH: Int, bufW: Int, bufH: Int, sensorDeg: Int, displayDeg: Int): PreviewFit {
        val d = ((displayDeg % 360) + 360) % 360
        // The picture as the person sees it on screen: landscape when the sensor and display turns cancel.
        val quarter = ((sensorDeg + d) % 180) == 90
        val aspect = if (quarter) bufH.toFloat() / bufW else bufW.toFloat() / bufH
        val vw = viewW.toFloat(); val vh = viewH.toFloat()
        val (shownW, shownH) = if (vw / vh > aspect) vh * aspect to vh else vw to vw / aspect
        // The display turn: the texture content stays in natural orientation, so turn it back by the display's angle.
        val rotate = ((360 - d) % 360).toFloat()
        val sideways = d == 90 || d == 270
        // Before the turn the picture's rectangle is the shown one, sides swapped if the turn is a quarter.
        val preW = if (sideways) shownH else shownW
        val preH = if (sideways) shownW else shownH
        return PreviewFit(preW / vw, preH / vh, rotate, shownW, shownH)
    }

    /** Sizes of one control slot (dp): the round control and Go live, fitted into the slot's width, never cut. */
    data class SlotSizes(val control: Int, val primary: Int)

    /**
     * Landscape (board r4-07): the controls beside the picture. [cols] 1 is a column of [n] rows; 2 puts the middle
     * control (Stop) alone on the middle row with pairs above and below. [boxDp] is each control's touch box, never
     * under 48 dp; [cellWdp] the width of one cell (control plus its label beside it). Lead, run 51904479070: five
     * 64 dp boxes in a ~250 dp column were drawn on top of each other, Stop included.
     */
    data class SidePlan(val cols: Int, val rows: Int, val rowDp: Int, val boxDp: Int, val cellWdp: Int,
                        /** Height left for the one-line label under each box (0 with labels beside, one column). */
                        val labelHdp: Int = 0)

    const val MIN_TARGET_DP = 48
    /** Gap between a box and its label, and below the label. */
    const val LABEL_GAP_DP = 4

    /**
     * [labelLineDp]: the height of one label line at the person's font scale. With more than one column the label
     * sits under its box on one line, so a row must hold a 48 dp box AND that line (run 775f24d0, font 2.0: every
     * label, Stop's included, was cut in half). Two columns when three rows fit that, else three columns in two rows
     * (Stop in the middle of the first). The label's text is shrunk to [SidePlan.labelHdp] by the caller.
     */
    fun sidePlan(availHdp: Int, panelWdp: Int, n: Int, labelLineDp: Int = 20): SidePlan {
        val one = availHdp / maxOf(1, n)
        if (one >= 56) return SidePlan(1, n, minOf(one, 76), (one - 4).coerceIn(MIN_TARGET_DP, 64), panelWdp)
        val need = MIN_TARGET_DP + labelLineDp + 2 * LABEL_GAP_DP
        val cols = if (availHdp / maxOf(1, sideRows(n, 2).size) >= need) 2 else 3
        val rows = sideRows(n, cols).size
        val r = minOf(availHdp / maxOf(1, rows), 96)
        val box = (r - labelLineDp - 2 * LABEL_GAP_DP).coerceIn(MIN_TARGET_DP, 64)
        return SidePlan(cols, rows, r, box, panelWdp / cols, labelHdp = maxOf(0, r - box - 2 * LABEL_GAP_DP))
    }

    /**
     * Indices per row for [sidePlan]: one per row; pairs with the middle one alone (Stop stays central); or, with
     * three columns, ISO, Stop, Mic on the first row (Stop in the middle) and Return, Switch on the second.
     */
    fun sideRows(n: Int, cols: Int): List<List<Int>> {
        if (cols == 1) return (0 until n).map { listOf(it) }
        if (cols >= 3) return if (n == 5) listOf(listOf(0, 2, 1), listOf(3, 4)) else (0 until n).chunked(3)
        val mid = n / 2
        val before = (0 until mid).chunked(2)
        val after = (mid + 1 until n).chunked(2)
        return before + listOf(listOf(mid)) + after
    }

    /** The side panel's width: what the picture (16:9 at full height) leaves, at least [minDp], at most 42 %. */
    fun sideWidthDp(screenWdp: Int, screenHdp: Int, minDp: Int): Int {
        val left = screenWdp - screenHdp * 16 / 9
        return maxOf(minDp, minOf(left, screenWdp * 42 / 100))
    }

    fun slotSizes(slotWidthDp: Int, side: Boolean): SlotSizes {
        val maxPrimary = if (side) 64 else 84
        val maxControl = if (side) 52 else 62
        // A margin on both sides of Go live (board: a round button, never flattened by its slot).
        val primary = minOf(maxPrimary, slotWidthDp - 6).coerceAtLeast(48)
        val control = minOf(maxControl, primary - 14).coerceAtLeast(44)
        return SlotSizes(control, primary)
    }

    /**
     * The largest text size (from [wantedPx] down to [minPx]) at which every word of [text] fits [widthPx] on its own,
     * so a label may wrap between words but never inside one (lead: "Rec/ord/ISO" at font scale 2.0). [measure] gives
     * a word's width at a size.
     */
    /**
     * The largest size from [wantedPx] down to [minPx] at which [text], wrapped greedily between words into lines no
     * wider than [widthPx], needs at most [maxLines] lines with no word wider than a line. A label at that size can
     * never draw outside its slot.
     */
    fun labelFitSize(text: String, widthPx: Float, wantedPx: Float, minPx: Float, maxLines: Int,
                     measure: (String, Float) -> Float): Float {
        val words = text.split(' ').filter { it.isNotEmpty() }
        fun lines(size: Float): Int? {
            if (words.any { measure(it, size) > widthPx }) return null
            var n = 1; var line = ""
            for (w in words) {
                val next = if (line.isEmpty()) w else "$line $w"
                if (line.isNotEmpty() && measure(next, size) > widthPx) { n++; line = w } else line = next
            }
            return n
        }
        var size = wantedPx
        while (size > minPx && (lines(size) ?: Int.MAX_VALUE) > maxLines) size = maxOf(minPx, size - 0.5f)
        return size
    }

    /** A label's text size and line count. [fits] is false only when even [minPx] cannot hold it (then: cut off). */
    data class LabelPlan(val px: Float, val lines: Int, val fits: Boolean)

    /**
     * The largest size from [wantedPx] down to [minPx] at which [text] fits [widthPx] x [heightPx] in at most
     * [maxLines] lines (words unbroken; a line is [lineFactor] x the size tall). Run 775f24d0, font 2.0 landscape: one
     * line of "Hold to stop live" could not fit a narrow cell at any size, and two lines did not fit the row's
     * height; the label was cut in half. Pure.
     */
    fun labelPlan(text: String, widthPx: Float, heightPx: Float, wantedPx: Float, minPx: Float, maxLines: Int,
                  lineFactor: Float, measure: (String, Float) -> Float): LabelPlan {
        val words = text.split(' ').filter { it.isNotEmpty() }
        fun lines(size: Float): Int? {
            if (words.any { measure(it, size) > widthPx }) return null
            var n = 1; var line = ""
            for (w in words) {
                val next = if (line.isEmpty()) w else "$line $w"
                if (line.isNotEmpty() && measure(next, size) > widthPx) { n++; line = w } else line = next
            }
            return n
        }
        var size = wantedPx
        while (size >= minPx) {
            val n = lines(size)
            if (n != null && n <= maxLines && n * size * lineFactor <= heightPx) return LabelPlan(size, n, true)
            size -= 0.5f
        }
        return LabelPlan(minPx, minOf(maxLines, lines(minPx) ?: maxLines), false)
    }

    /** The smallest label text, in dp (lead: the 13 sp default at font scale 1.0; never smaller for large text). */
    const val LABEL_FLOOR_DP = 13

    /**
     * A shorter label for a cell where the full one cannot fit at [LABEL_FLOOR_DP] (lead: a different arrangement or
     * a shorter label, never smaller text). The control's spoken name stays the full label. Null: no shorter form.
     */
    fun shortLabel(label: String): String? = when (label) {
        "Hold to stop live" -> "Hold: stop"
        "Hold to stop ISO" -> "Hold: stop ISO"
        "ISO needs the camera" -> "No camera"
        "Record ISO" -> "ISO"
        "ISO unavailable while live" -> "ISO unavailable"
        "Stop ISO to go live" -> "Stop ISO"
        "Mic muted" -> "Muted"
        "Mic in call" -> "In call"
        "Return off" -> "Ret. off"
        "Return on" -> "Ret. on"
        LiveScreenModel.NOT_DURING_ISO -> "After ISO"
        else -> null
    }

    fun wordFitSize(text: String, widthPx: Float, wantedPx: Float, minPx: Float, measure: (String, Float) -> Float): Float {
        val words = text.split(' ').filter { it.isNotEmpty() }
        var size = wantedPx
        while (size > minPx && words.any { measure(it, size) > widthPx }) size = maxOf(minPx, size - 0.5f)
        return size
    }
}
