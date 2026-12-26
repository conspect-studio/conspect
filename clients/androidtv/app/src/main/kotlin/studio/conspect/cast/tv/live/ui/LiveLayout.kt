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
    fun wordFitSize(text: String, widthPx: Float, wantedPx: Float, minPx: Float, measure: (String, Float) -> Float): Float {
        val words = text.split(' ').filter { it.isNotEmpty() }
        var size = wantedPx
        while (size > minPx && words.any { measure(it, size) > widthPx }) size = maxOf(minPx, size - 0.5f)
        return size
    }
}
