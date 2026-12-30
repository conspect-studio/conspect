package studio.conspect.cast.tv.live.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PreviewOpenGenerationTest {
    @Test fun switchWaitsForPendingOpenOrWorkerCloseAndRetriesOnlyOnce() {
        for (pending in listOf(true, false)) {
            val opens = PreviewOpenGeneration()
            val retry = PreviewReattach()
            var posted = false
            val old = opens.attach { posted = retry.released() }!!
            retry.acquired()
            if (!pending) assertNull(opens.resolved(old))
            val workerRelease = opens.detach(old)
            assertTrue(retry.deferIfOwned())
            assertTrue(retry.deferIfOwned())
            assertFalse(retry.takeReady())
            assertFalse(posted)
            requireNotNull(workerRelease ?: opens.resolved(old)).invoke()
            assertTrue(posted)
            assertTrue(retry.takeReady())
            assertFalse(retry.takeReady())
            assertNotNull(opens.attach { })
        }
    }

    @Test fun pauseCancelsWantedAttachEvenAfterMainCallbackWasPosted() {
        val retry = PreviewReattach()
        retry.acquired()
        assertTrue(retry.deferIfOwned())
        retry.cancel()
        assertFalse(retry.released())
        assertFalse(retry.deferIfOwned())
        retry.acquired()
        assertTrue(retry.deferIfOwned())
        assertTrue(retry.released())
        retry.cancel()
        assertFalse(retry.takeReady())
    }

    @Test fun detachMakesPendingOpenStaleAndLaterAttachGetsIndependentGeneration() {
        val state = PreviewOpenGeneration()
        val released = mutableListOf<String>()
        val old = state.attach { released += "old" }!!
        assertTrue(state.isCurrent(old))
        assertNull(state.detach(old))
        assertFalse(state.isCurrent(old))
        assertTrue(state.hasPendingOpen(old))

        assertNull(state.attach { released += "new" })
        assertEquals(0, released.size)
        assertEquals(1, state.resolved(old)?.let { it(); released.size })
        val next = state.attach { released += "new" }!!
        assertTrue(state.isCurrent(next))
        assertNull(state.detach(old))
        assertTrue(state.isCurrent(next))
        assertEquals(listOf("old"), released)
    }

    @Test fun detachedPendingGenerationBlocksNewOpenUntilItsCallbackReturns() {
        val state = PreviewOpenGeneration()
        val old = state.attach { }!!
        assertNull(state.detach(old))
        assertTrue(state.hasPendingOpen(old))
        assertFalse(state.isCurrent(old))
        assertNotNull(state.resolved(old))
        assertFalse(state.hasPendingOpen(old))

        val next = state.attach { }!!
        assertTrue(state.isCurrent(next))
        assertFalse(state.isCurrent(old))
    }

    @Test fun synchronousOpenFailureResolvesPendingOwnership() {
        val state = PreviewOpenGeneration()
        val generation = state.attach { }!!
        assertNull(state.resolved(generation))
        assertNotNull(state.detach(generation))
        assertNull(state.detach(generation))
        assertFalse(state.hasPendingOpen(generation))
        assertNull(state.resolved(generation))
    }
}
