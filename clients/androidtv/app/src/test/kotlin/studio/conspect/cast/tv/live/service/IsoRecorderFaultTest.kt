package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

class IsoRecorderFaultTest {
    @Test fun faultBeforeListenerIsReplayedOnce() {
        val fault = IsoRecorderFault()
        var calls = 0
        fault.report()
        fault.report()
        fault.listener = { calls++ }
        assertEquals(1, calls)
        fault.listener = { calls++ }
        fault.report()
        assertEquals(1, calls)
    }

    @Test fun listenerBeforeFaultIsCalledOnce() {
        val fault = IsoRecorderFault()
        var calls = 0
        fault.listener = { calls++ }
        assertEquals(0, calls)
        fault.report()
        fault.report()
        assertEquals(1, calls)
    }
}
