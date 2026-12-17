package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Test

class TakeGateTest {
    private val gate = TakeGate()

    @Test fun foregroundLossInvalidatesQueuedStartEvenAfterReturn() {
        val take = requireNotNull(gate.begin("0", false))
        assertTrue(gate.stop())
        assertFalse(take.enabled())
        assertFalse(gate.started(take))
        assertNull(gate.begin("0", false))
        assertTrue(gate.finished(take))
        val next = requireNotNull(gate.begin("1", true))
        assertFalse(gate.finished(take))
        assertFalse(gate.started(take))
        assertTrue(next.enabled())
        assertTrue(gate.started(next))
    }

    @Test fun stopIsIdempotentAndNeverReleasesTheSlotBeforeCleanup() {
        val take = requireNotNull(gate.begin("0", false))
        assertFalse(take.microphone)
        assertTrue(gate.started(take))
        assertFalse(gate.started(take))
        assertNull(gate.begin("1", true))
        assertTrue(gate.stop())
        assertFalse(gate.stop())
        assertFalse(take.enabled())
        assertNull(gate.begin("1", false))
        assertTrue(gate.finished(take))
        assertFalse(gate.finished(take))
        assertFalse(gate.stop())
    }

    @Test fun earlyFailureReleasesOnlyItsOwnTake() {
        assertNull(gate.begin("  ", true))
        val failed = requireNotNull(gate.begin("0", false))
        assertTrue(gate.finished(failed))
        assertFalse(failed.enabled())
        assertNotNull(gate.begin("0", false))
    }
}
