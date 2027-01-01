package studio.conspect.cast.tv.live.service

import org.junit.Assert.*
import org.junit.Test

class IsoSaveLeasesTest {
    private var running = false
    private var stops = 0
    private val cancelled = mutableListOf<Runnable>()
    private val leases = IsoSaveLeases({ cancelled.add(it) }, { running }) { stops++ }

    @Test fun timeoutAndLateCallbackCannotRetireAnotherTake() {
        val first = leases.begin()
        val second = leases.begin()
        first.run(); first.run()
        assertTrue(leases.active)
        assertEquals(0, stops)
        second.run(); second.run()
        assertFalse(leases.active)
        assertEquals(1, stops)
        assertEquals(listOf(first, second), cancelled)
    }

    @Test fun newBroadcastKeepsItsLocks() {
        val done = leases.begin()
        running = true
        done.run()
        assertFalse(leases.active)
        assertEquals(0, stops)
    }

    @Test fun destructionCancelsTimeoutAndIgnoresLatePublication() {
        val done = leases.begin()
        leases.destroy()
        done.run()
        assertEquals(listOf(done), cancelled)
        assertFalse(leases.active)
        assertEquals(0, stops)
    }
}
