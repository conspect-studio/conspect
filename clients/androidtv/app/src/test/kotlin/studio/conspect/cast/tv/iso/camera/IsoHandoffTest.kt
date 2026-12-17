package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test

class IsoHandoffTest {
    private val events = mutableListOf<String>()
    private val handoff = IsoHandoff(
        submit = { events += "live-only"; 9 },
        drained = { events += "finalize" },
        fail = { events += "close" },
    )

    @Test fun onlyOriginalSequenceDrainFinalizesAndNeverResubmitsRecorder() {
        handoff.begin(7)
        handoff.ended(8)
        assertEquals(listOf("live-only"), events)
        handoff.ended(7)
        handoff.ended(7)
        handoff.timeout()
        assertEquals(listOf("live-only", "finalize"), events)
        handoff.ended(9)
        assertEquals("close", events.last())
    }

    @Test fun missingDrainOrAbortFailsClosedAndIgnoresLateEvents() {
        handoff.begin(7)
        handoff.timeout()
        handoff.ended(7)
        handoff.ended(9)
        assertEquals(listOf("live-only", "close"), events)
    }

    @Test fun rejectedReplacementDoesNotPretendToDrain() {
        val rejected = IsoHandoff({ error("unsupported") }, { events += "finalize" }, { events += "close" })
        rejected.begin(4)
        rejected.ended(4)
        assertEquals(listOf("close"), events)
    }

    @Test fun stopAllDuringDrainCancelsHandoff() {
        handoff.begin(7)
        handoff.abort()
        handoff.ended(7)
        handoff.timeout()
        assertEquals(listOf("live-only", "close"), events)
    }

    @Test fun cameraCloseAndNativeStopJoinInEitherOrder() {
        for (cameraFirst in listOf(true, false)) {
            val results = mutableListOf<Pair<IsoReason, Boolean>>()
            val barrier = IsoFinishBarrier { reason, finalized -> results += reason to finalized }
            barrier.start()
            if (cameraFirst) barrier.closed(IsoReason.FOREGROUND_LOST, true) else barrier.saved(true, true)
            assertTrue(results.isEmpty())
            if (cameraFirst) barrier.saved(true, true) else barrier.closed(IsoReason.FOREGROUND_LOST, true)
            assertEquals(listOf(IsoReason.FOREGROUND_LOST to true), results)
        }
    }

    @Test fun nativeFailureOverridesOptimisticCameraResult() {
        val barrier = IsoFinishBarrier { reason, finalized -> events += "$reason:$finalized" }
        barrier.start()
        barrier.closed(IsoReason.STOPPED, true)
        barrier.saved(false, false)
        assertEquals(listOf("ERROR:false"), events)
    }
}
