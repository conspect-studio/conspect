package studio.conspect.cast.tv.iso.ui

import org.junit.Assert.*
import org.junit.Test

class CaptureChoiceTest {
    @Test fun everyBothCombinationRequiresBothCameraChoicesAndDescribesEachMic() {
        for (mask in 0..15) {
            val draft = CaptureChoice(true)
            assertNull(draft.ready())
            CaptureChoice.Switch.entries.forEachIndexed { i, field -> draft.set(field, mask and (1 shl i) != 0) }
            val selection = draft.ready()
            if (mask and 5 != 5) {
                assertNull(selection)
                continue
            }
            assertNotNull(selection)
            assertEquals(mask and 2 != 0, selection!!.shareMic)
            assertEquals(mask and 8 != 0, selection.recordMic)
            assertEquals("Will share video" + (if (selection.shareMic) " + mic" else " only") +
                (if (selection.recordMic) ". File: video + mic." else ". File: silent."), draft.summary())
            assertEquals(selection, draft.submit(selection))
            assertNull(draft.submit(selection))
        }
    }

    @Test fun shareAloneNeverRequiresCameraOrCarriesRecordingConsent() {
        val draft = CaptureChoice(false)
        draft.set(CaptureChoice.Switch.RECORD_MIC, true)
        draft.set(CaptureChoice.Switch.SAVE_CAMERA, true)
        assertNull(draft.ready())
        draft.set(CaptureChoice.Switch.SHARE_MIC, true)
        val choice = checkNotNull(draft.ready())
        assertFalse(choice.shareCamera || choice.recordMic || choice.saveCamera)
        assertTrue(choice.shareMic)
        assertEquals("Will share microphone only. No local recording.", draft.summary())
        assertEquals(choice, draft.submit(choice))
    }

    @Test fun staleAndForeignConfirmationsCannotSubmitEvenAfterToggleRoundTrip() {
        fun draft() = CaptureChoice(false).apply { set(CaptureChoice.Switch.SHARE_CAMERA, true) }
        val current = draft()
        val stale = checkNotNull(current.ready())
        current.set(CaptureChoice.Switch.SHARE_MIC, true)
        current.set(CaptureChoice.Switch.SHARE_MIC, false)
        assertNull(current.submit(stale))
        assertNull(current.submit(checkNotNull(draft().ready())))
        assertNotNull(current.submit(checkNotNull(current.ready())))
    }

    @Test fun resetInvalidatesAllChoicesAndCannotRearmAnOldForm() {
        val draft = CaptureChoice(true)
        CaptureChoice.Switch.entries.forEach { draft.set(it, true) }
        val before = checkNotNull(draft.ready())
        draft.close()
        CaptureChoice.Switch.entries.forEach { draft.set(it, true) }
        assertNull(draft.ready())
        assertNull(draft.submit(before))
    }
}
