package studio.conspect.cast.tv.live.ui

import org.junit.Assert.assertEquals
import org.junit.Test
import studio.conspect.cast.tv.iso.camera.recordingRotation

/**
 * Lead, run 51873903508: the landscape preview lay on its side. The turn left to apply is what makes the buffer
 * upright minus what the texture already did, read from its own transform (GLConsumer::computeTransformMatrix).
 */
class PreviewTurnTest {
    private fun m(a: Float, b: Float, c: Float, d: Float) = FloatArray(16).also { it[0] = a; it[1] = b; it[4] = c; it[5] = d }

    @Test fun readsTheTurnFromTheTextureMatrix() {
        assertEquals(0, LiveLayout.textureTurn(m(1f, 0f, 0f, -1f)))
        assertEquals(90, LiveLayout.textureTurn(m(0f, -1f, -1f, 0f)))
        assertEquals(180, LiveLayout.textureTurn(m(-1f, 0f, 0f, 1f)))
        assertEquals(270, LiveLayout.textureTurn(m(0f, 1f, 1f, 0f)))
        // A crop scales the entries but keeps the signs.
        assertEquals(90, LiveLayout.textureTurn(m(0f, -0.98f, -0.99f, 0f)))
    }

    @Test fun portraitWithTheSensorTurnAppliedNeedsNoMore() {
        val f = LiveLayout.previewFitFor(1080, 2000, 1280, 720, 90, recordingRotation(90, 0, false))
        assertEquals(0f, f.rotateDeg, 0f)
        assertEquals(1080f, f.shownW, 0.5f)
    }

    @Test fun landscapeTurnsOnlyWhatTheTextureLeft() {
        // Display 90 (rotation 1): upright needs 0 for a 90° sensor. A texture that applied 90 is turned back 270.
        val a = LiveLayout.previewFitFor(2000, 600, 1280, 720, 90, recordingRotation(90, 1, false))
        assertEquals(270f, a.rotateDeg, 0f)
        assertEquals(600f, a.shownH, 0.5f); assertEquals(600f * 1280 / 720, a.shownW, 0.5f)
        // A texture that already folded the display in (turn 0 here) needs nothing more: the emulator's case.
        val b = LiveLayout.previewFitFor(2000, 600, 1280, 720, 0, recordingRotation(90, 1, false))
        assertEquals(0f, b.rotateDeg, 0f)
        assertEquals(b.shownW / 2000f, b.sx, 0.001f)
    }

    @Test fun theCatalogTurnFollowsTheHold() {
        // Back camera at 90: portrait 90, landscape (display 90) 0, reverse landscape 180. Front at 270: portrait 270.
        assertEquals(90, recordingRotation(90, 0, false))
        assertEquals(0, recordingRotation(90, 1, false))
        assertEquals(180, recordingRotation(90, 3, false))
        assertEquals(270, recordingRotation(270, 0, true))
    }
}
