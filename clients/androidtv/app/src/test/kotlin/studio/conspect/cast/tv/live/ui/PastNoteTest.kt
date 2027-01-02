package studio.conspect.cast.tv.live.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** Lead, run 51873903508: "Didn't go live · nothing was sent" stayed on screen while the chip said Sending. */
class PastNoteTest {
    private val didnt = "Didn't go live · nothing was sent"

    @Test fun theLastOutcomeShowsOnlyOnTheIdlePreview() {
        assertEquals(didnt, LiveScreenModel.pastNote(null, didnt, LivePhase.IDLE))
        for (p in listOf(LivePhase.CONNECTING, LivePhase.SENDING, LivePhase.NOT_SENDING))
            assertNull(p.name, LiveScreenModel.pastNote(null, didnt, p))
    }

    @Test fun theAwayNoteBelongsToTheRunningBroadcast() {
        val away = "Not sending for 2 min while you were away"
        assertEquals(away, LiveScreenModel.pastNote(away, didnt, LivePhase.SENDING))
    }
}
