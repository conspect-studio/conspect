package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test

class IsoHandoffTest {
    private val events = mutableListOf<String>()

    @Test fun slowNativeStopNeverDelaysCameraCloseAndReportsOnlyAfterRelease() {
        val pending = ArrayDeque<() -> Unit>()
        val callbacks = ArrayDeque<() -> Unit>()
        val barrier = IsoFinishBarrier { reason, saved -> events += "$reason:$saved" }
        barrier.start()
        finalizeRecorder(launch = { pending.add(it) }, stop = { events += "stop" },
            release = { events += "release" }, dispatch = { callbacks.add(it) }) { stopped, released ->
            barrier.saved(stopped, released)
        }
        barrier.closed(IsoReason.FOREGROUND_LOST, true)
        assertTrue(events.isEmpty())
        pending.removeFirst().invoke()
        assertEquals(listOf("stop", "release"), events)
        callbacks.removeFirst().invoke()
        assertEquals(listOf("stop", "release", "FOREGROUND_LOST:true"), events)
    }

    @Test fun rejectedFinalizerLaunchStillReleasesExactlyOnceAndReportsStopFailure() {
        finalizeRecorder(launch = { throw java.util.concurrent.RejectedExecutionException() },
            stop = { events += "stop"; error("storage") }, release = { events += "release" },
            dispatch = { it() }) { stopped, released -> events += "$stopped:$released" }
        assertEquals(listOf("stop", "release", "false:true"), events)
    }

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

    @Test fun failedFileStopAfterHandoffKeepsVideoOnlyWhenRecorderReleased() {
        for (released in listOf(true, false)) {
            val terminal = mutableListOf<Pair<IsoReason, Boolean>>()
            val barrier = IsoFinishBarrier { reason, saved -> terminal += reason to saved }
            barrier.start()
            assertTrue(barrier.requiresMicrophone(true))
            barrier.saved(false, released, stopAll = { events += "stop-all" }) { cause, saved ->
                events += "$cause:$saved"
            }
            assertEquals(!released, barrier.requiresMicrophone(true))
            assertEquals(if (released) listOf("ERROR:false") else listOf("stop-all", "ERROR:false"), events)
            events.clear()
            assertTrue(terminal.isEmpty())
            barrier.closed(IsoReason.STOPPED, true)
            assertEquals(listOf(IsoReason.ERROR to false), terminal)
        }
    }

    @Test fun releaseFailureAfterSuccessfulStopPreservesFileAndStopsVideo() {
        val barrier = IsoFinishBarrier { cause, saved -> events += "session:$cause:$saved" }
        barrier.start()
        barrier.saved(true, false, stopAll = { events += "stop-all" }) { reason, saved ->
            events += "file:$reason:$saved"
        }
        assertTrue(barrier.requiresMicrophone(true))
        barrier.closed(IsoReason.STOPPED, false)
        assertEquals(listOf("stop-all", "file:ERROR:true", "session:ERROR:true"), events)
    }

    @Test fun recorderLimitWhileDrainingCannotRetireTheIndependentVideoSinkOrClaimSuccess() {
        val barrier = IsoFinishBarrier { cause, saved -> events += "session:$cause:$saved" }
        barrier.start()
        barrier.recorderFault { error("unexpected stop") }
        assertTrue(barrier.requiresMicrophone(true))
        barrier.saved(true, true, stopAll = { error("unexpected stop") }) { cause, saved ->
            events += "file:$cause:$saved"
        }
        assertEquals(listOf("file:ERROR:true"), events)
        assertFalse(barrier.requiresMicrophone(true))
        barrier.closed(IsoReason.STOPPED, false)
        assertEquals(listOf("file:ERROR:true", "session:ERROR:true"), events)
    }

    @Test fun staleRecorderCallbackAfterReleaseCannotChangeTheResultOrCloseVideo() {
        val barrier = IsoFinishBarrier { cause, saved -> events += "$cause:$saved" }
        barrier.start()
        barrier.saved(true, true)
        barrier.recorderFault { error("stale stop") }
        barrier.closed(IsoReason.STOPPED, true)
        assertEquals(listOf("STOPPED:true"), events)
    }

    @Test fun recorderFailureRacingStopIsNotHiddenByFirstRequestWinning() {
        val barrier = IsoFinishBarrier { cause, saved -> events += "$cause:$saved" }
        barrier.recorderFault { events += "stop" }
        barrier.start()
        barrier.closed(IsoReason.STOPPED, true)
        barrier.saved(true, true)
        assertEquals(listOf("stop", "ERROR:true"), events)
    }

    @Test fun serviceDeathWhileDrainingStillStopsEverything() {
        val barrier = IsoFinishBarrier { cause, saved -> events += "$cause:$saved" }
        barrier.start()
        barrier.recorderFault(serverDied = true) { events += "stop" }
        barrier.saved(true, true)
        barrier.closed(IsoReason.STOPPED, true)
        assertEquals(listOf("stop", "ERROR:true"), events)
    }

    @Test fun onlyConfirmedReleaseEndsIsoMicrophoneChecks() {
        val barrier = IsoFinishBarrier { cause, saved -> events += "$cause:$saved" }
        assertTrue(barrier.requiresMicrophone(true))
        assertEquals(false, barrier.requiresMicrophone(false))
        barrier.start()
        barrier.saved(true, true, IsoReason.FOREGROUND_LOST, stopAll = { error("stop") }) { reason, saved ->
            assertEquals(IsoReason.FOREGROUND_LOST, reason)
            assertTrue(saved)
        }
        assertEquals(false, barrier.requiresMicrophone(true))
        assertEquals(null, blocked(true, true, barrier.requiresMicrophone(true), false))
        assertEquals(IsoReason.PERMISSION_LOST, blocked(true, false, barrier.requiresMicrophone(true), false))
        assertEquals(IsoReason.FOREGROUND_LOST, blocked(false, true, barrier.requiresMicrophone(true), false))
        barrier.closed(IsoReason.FOREGROUND_LOST, false)
        assertEquals(listOf("FOREGROUND_LOST:true"), events)
    }
}
