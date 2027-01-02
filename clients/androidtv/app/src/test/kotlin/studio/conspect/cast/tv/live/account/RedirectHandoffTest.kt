package studio.conspect.cast.tv.live.account

import org.junit.Assert.*
import org.junit.Test

class RedirectHandoffTest {
    @Test fun lateResumeSurvivesRecreationWithAnOlderSavedState() {
        val handoff = RedirectHandoff<String>()
        assertFalse(handoff.resumeRequested)
        assertTrue(handoff.begin("callback"))
        handoff.requestResume(true) // Live intent after the old screen saved its state.
        handoff.complete("saved")
        handoff.requestResume(false) // Replacement has only the original callback intent.
        handoff.attach { assertTrue(handoff.resumeRequested); true }
        assertFalse(handoff.active)
    }

    @Test fun competingCallbackCannotReplaceRunningOrUndeliveredExchange() {
        val handoff = RedirectHandoff<String>()
        assertTrue(handoff.begin("first"))
        assertFalse(handoff.begin("second"))
        handoff.complete("saved")
        assertFalse(handoff.begin("second"))
        handoff.attach { assertEquals("saved", it); true }
        assertFalse(handoff.begin("first"))
        assertTrue(handoff.begin("second"))
        handoff.complete("cancelled")
        handoff.attach { assertEquals("cancelled", it); true }
        assertFalse(handoff.active)
    }

    @Test fun finishingObserverCanDeclineResult() {
        val handoff = RedirectHandoff<String>()
        assertTrue(handoff.begin("callback"))
        handoff.attach { false }
        handoff.complete("done")
        assertTrue(handoff.active)
        handoff.attach { assertEquals("done", it); true }
        assertFalse(handoff.active)
    }

    @Test fun recreationTransfersResultWithoutSecondExchange() {
        for (completeBeforeAttach in listOf(false, true)) {
            val handoff = RedirectHandoff<String>()
            val results = mutableListOf<String>()
            val old: (String) -> Boolean = { fail("retired screen received $it"); false }
            assertTrue(handoff.begin("callback"))
            handoff.attach(old)
            handoff.detach(old)
            assertFalse(handoff.begin("callback"))
            if (completeBeforeAttach) handoff.complete("done")
            handoff.attach { results += it; true }
            handoff.detach(old)
            if (!completeBeforeAttach) handoff.complete("done")
            handoff.attach { fail("result replayed"); false }
            assertEquals(listOf("done"), results)
            assertFalse(handoff.active)
            assertFalse(handoff.begin("callback"))
        }
    }
}
