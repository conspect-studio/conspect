package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test

class LiveRouteTest {
    private val requests = mutableListOf<List<String>>()
    private val outcomes = mutableListOf<Boolean>()
    private val local = listOf("recorder", "preview")
    private var failures = 0
    private val route = LiveRoute(local, "live", { targets ->
        requests += targets
        if (failures-- > 0) error("request rejected")
        requests.size
    }, { outcomes += it })

    @Test fun swapKeepsRecorderAndPreviewWithoutReopeningOrRestarting() {
        route.start()
        route.detach()
        route.detach()
        assertEquals(listOf(local + "live", local), requests)
        route.sequenceEnded(2)
        assertTrue(outcomes.isEmpty())
        route.sequenceEnded(1)
        route.sequenceEnded(1)
        route.closed()
        assertEquals(listOf(true), outcomes)
    }

    @Test fun grantLossBeforeStartDoesNotSubmitOrFallBack() {
        route.detach()
        assertThrows(IllegalStateException::class.java) { route.start() }
        assertTrue(requests.isEmpty())
        assertEquals(listOf(true), outcomes)
    }

    @Test fun failedReplacementRetainsLocalTargetsAndRetriesWithoutNewLiveRequest() {
        route.start()
        failures = 1
        route.detach()
        assertTrue(route.needsRetry)
        route.detach()
        assertFalse(route.needsRetry)
        assertEquals(listOf(local + "live", local, local), requests)
        route.sequenceEnded(1)
        assertEquals(listOf(true), outcomes)
    }

    @Test fun unconfirmedDetachDoesNotClaimSafeReleaseOrResubmitLive() {
        route.start()
        failures = 10
        repeat(6) { route.detach() }
        assertFalse(route.needsRetry)
        assertEquals(listOf(false), outcomes)
        assertEquals(1, requests.count { "live" in it })
        assertEquals(4, requests.size)
        route.closed()
        assertEquals(1, outcomes.size)
    }

    @Test fun unexpectedLiveSequenceEndResumesOnlyLocalTargets() {
        route.start()
        route.sequenceEnded(1)
        assertEquals(listOf(local + "live", local), requests)
        assertEquals(listOf(true), outcomes)
    }

    @Test fun unsupportedCombinationAndAliasingAreRejected() {
        assertThrows(IllegalArgumentException::class.java) { LiveRoute(local, "preview", { 1 }, {}) }
        assertFalse(liveCombinationAllowed(3, 27) { true })
        assertFalse(liveCombinationAllowed(3, 28) { error("API 29 required") })
        assertTrue(liveCombinationAllowed(3, 29) { true })
        assertFalse(liveCombinationAllowed(3, 35) { false })
        assertTrue(liveCombinationAllowed(3, 35) { true })
        assertTrue(liveCombinationAllowed(2, 23) { error("no API 28 call") })
    }

    @Test fun revokeBeforeBindingOrDuringActivationCannotReenableForwarding() {
        for (beforeBind in listOf(false, true)) {
            val gate = LiveOptIn()
            var signals = 0
            gate.claim()
            assertFalse(gate.acceptingFrames)
            if (beforeBind) gate.stop()
            gate.bind { signals++ }
            gate.stop()
            gate.activate()
            gate.stop()
            assertEquals(1, signals)
            assertFalse(gate.acceptingFrames)
            assertThrows(IllegalStateException::class.java) { gate.claim() }
        }
    }

    @Test fun missingSequenceCompletionReportsUnconfirmedOnce() {
        route.start()
        route.detach()
        route.timeout()
        route.sequenceEnded(1)
        route.closed()
        assertEquals(listOf(false), outcomes)
    }
}
