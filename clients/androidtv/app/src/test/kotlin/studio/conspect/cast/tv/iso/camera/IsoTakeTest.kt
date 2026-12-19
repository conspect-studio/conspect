package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class IsoTakeTest {
    private val events = mutableListOf<String>()
    private var denial: IsoReason? = null
    private var failedStep = ""
    private val deadlines = mutableListOf<() -> Unit>()
    private val gate = CameraGate()
    private fun step(name: String) {
        events += name
        check(name != failedStep)
    }

    private val take = IsoTake(
        object : Capture {
            override fun open() = step("open")
            override fun configure() = step("configure")
            override fun start() = step("start")
            override fun stopRepeating() = step("stopRepeating")
            override fun stop() = step("stop")
            override fun release() = step("release")
            override fun closeCamera() = step("close")
        },
        denied = { denial },
        started = { step("started") },
        finished = { reason, finalized -> step("$reason:$finalized") },
        schedule = { _, task -> deadlines += task },
        gate = gate,
    )

    @Test fun noSensorAccessWithoutForegroundAndRequiredPermissions() {
        denial = IsoReason.PERMISSION_LOST
        take.begin()
        assertEquals(listOf("PERMISSION_LOST:false"), events)
        assertEquals(IsoReason.FOREGROUND_LOST, blocked(false, true, false, true))
        assertEquals(IsoReason.PERMISSION_LOST, blocked(true, false, false, true))
        assertEquals(IsoReason.PERMISSION_LOST, blocked(true, true, true, false))
        assertEquals(null, blocked(true, true, false, false))
    }

    @Test fun cancellationDuringOpenWaitsForLateCameraThenCloseExactlyOnce() {
        take.begin()
        take.end(IsoReason.CANCELLED)
        assertEquals(listOf("open"), events)
        take.opened()
        take.end(IsoReason.ERROR)
        assertEquals(listOf("open", "release", "close"), events)
        take.closed()
        take.closed()
        assertEquals("CANCELLED:false", events.last())
        assertEquals(4, events.size)
    }

    @Test fun recheckAtConfigurationAndIgnoreStaleCallbacks() {
        take.begin()
        take.opened()
        denial = IsoReason.FOREGROUND_LOST
        take.configured()
        take.configured()
        take.closed()
        assertEquals(listOf("open", "configure", "release", "close", "FOREGROUND_LOST:false"), events)
    }

    @Test fun permissionLossFinalizesInterruptedRecordingBeforeReporting() {
        record()
        denial = IsoReason.PERMISSION_LOST
        take.checkAccess()
        take.end(IsoReason.STOPPED)
        assertEquals(listOf("open", "configure", "start", "started", "stopRepeating", "stop", "release", "close"), events)
        take.closed()
        assertEquals("PERMISSION_LOST:true", events.last())
    }

    @Test fun failedStartDoesNotCallStop() {
        failedStep = "start"
        record()
        take.closed()
        assertFalse(events.contains("stop"))
        assertEquals(listOf("stopRepeating", "release", "close", "ERROR:false"), events.takeLast(4))
        assertTrue(events.contains("release"))
        assertEquals("ERROR:false", events.last())
    }

    @Test fun shortTakeStopFailureStillReleasesAndNeverClaimsSuccess() {
        record()
        failedStep = "stop"
        take.end(IsoReason.STOPPED)
        take.closed()
        assertEquals(listOf("release", "close", "ERROR:false"), events.takeLast(3))
    }

    @Test fun failedOpenDoesNotWaitForCallbackThatCannotArrive() {
        failedStep = "open"
        take.begin()
        assertEquals("ERROR:false", events.last())
    }

    @Test fun cleanStopReportsOnceAfterClose() {
        record()
        take.end(IsoReason.STOPPED)
        take.closed()
        take.end(IsoReason.ERROR)
        assertEquals("STOPPED:true", events.last())
        assertEquals(1, events.count { it == "stop" })
    }

    @Test fun cancellationDuringPreflightIsNotReportedAsCameraFailure() {
        failedStep = "open"
        val pending = IsoTake(object : Capture {
            override fun open() {
                denial = IsoReason.CANCELLED
                step("open")
            }
            override fun configure() = error("unexpected configure")
            override fun start() = error("unexpected start")
            override fun stopRepeating() = error("unexpected stopRepeating")
            override fun stop() = error("unexpected stop")
            override fun release() = error("unexpected release")
            override fun closeCamera() = error("unexpected close")
        }, { denial }, {}, { cause, _ -> step(cause.name) }, { _, _ -> }, gate)
        pending.begin()
        assertEquals("CANCELLED", events.last())
    }

    @Test fun disconnectInsteadOfOpenStillWaitsForDeviceClose() {
        take.begin()
        take.opened(failed = true)
        assertEquals(listOf("open", "release", "close"), events)
        take.closed()
        assertEquals("ERROR:false", events.last())
    }

    @Test fun releaseFailureDoesNotSkipCameraClose() {
        record()
        failedStep = "release"
        take.end(IsoReason.STOPPED)
        take.closed()
        assertEquals(listOf("release", "close", "ERROR:true"), events.takeLast(3))
        assertFalse(take.releaseConfirmed)
        assertFalse(gate.acquire(Any()))
    }

    @Test fun slowRecorderReleaseKeepsGateAfterCameraClose() {
        record()
        take.recorderTransferred()
        take.end(IsoReason.FOREGROUND_LOST)
        take.closed()
        assertFalse(take.releaseConfirmed)
        assertFalse(gate.acquire(Any()))
        take.recorderFinished(released = true)
        assertTrue(take.releaseConfirmed)
        assertTrue(gate.acquire(Any()))
    }

    @Test fun confirmedRecorderReleaseStillWaitsForCameraClose() {
        record()
        take.recorderTransferred()
        take.recorderFinished(released = true)
        take.end(IsoReason.STOPPED)
        assertFalse(gate.acquire(Any()))
        take.closed()
        assertTrue(gate.acquire(Any()))
    }

    @Test fun failedAsynchronousReleaseQuarantinesEvenAfterCameraClose() {
        record()
        take.recorderTransferred()
        take.end(IsoReason.ERROR)
        take.closed()
        take.recorderFinished(released = false)
        assertFalse(take.releaseConfirmed)
        assertFalse(gate.acquire(Any()))
    }

    @Test fun delayedRecorderCannotUndoCameraTimeoutQuarantine() {
        record()
        take.recorderTransferred()
        take.end(IsoReason.STOPPED)
        deadlines.toList().forEach { it() }
        take.recorderFinished(released = true)
        take.closed()
        assertFalse(gate.acquire(Any()))
    }

    @Test fun missingCloseCallbackQuarantinesCameraAndDoesNotDiscardFinalizedClip() {
        record()
        take.end(IsoReason.STOPPED)
        deadlines.toList().forEach { it() }
        assertEquals("ERROR:true", events.last())
        assertFalse(gate.acquire(Any()))
        take.closed()
        take.configured()
        assertEquals(1, events.count { ':' in it })
    }

    @Test fun closeExceptionRetriesThenFailsClosedWithoutSecondCompletion() {
        record()
        failedStep = "close"
        take.end(IsoReason.STOPPED)
        deadlines.toList().forEach { it() }
        assertEquals(2, events.count { it == "close" })
        assertEquals("ERROR:true", events.last())
        assertFalse(gate.acquire(Any()))
        take.closed()
        assertEquals(1, events.count { ':' in it })
    }

    @Test fun deviceErrorWhileRecordingFinalizesEvenIfRepeatingStopFails() {
        record()
        failedStep = "stopRepeating"
        take.opened(failed = true)
        take.closed()
        assertEquals(listOf("stop", "release", "close", "ERROR:true"), events.takeLast(4))
        assertTrue(gate.acquire(Any()))
    }

    @Test fun staleTimersAndLateClosureCannotReleaseNextOwner() {
        record()
        deadlines.toList().forEach { it() }
        assertEquals("started", events.last())
        take.end(IsoReason.STOPPED)
        take.closed()
        assertTrue(gate.acquire(Any()))
        deadlines.toList().forEach { it() }
        take.closed()
        assertFalse(gate.acquire(Any()))
        assertEquals("STOPPED:true", events.last())
    }

    @Test fun cancelledOpenWithoutCallbackEndsInQuarantine() {
        take.begin()
        take.end(IsoReason.CANCELLED)
        deadlines.single()()
        assertEquals(listOf("open", "ERROR:false"), events)
        assertFalse(gate.acquire(Any()))
    }

    @Test fun previewNeverPreparesRecorderAndTransferWaitsForClose() {
        val targets = captureTargets("texture", null) { error("must not prepare recorder") }
        assertEquals(listOf("texture"), targets)
        record()
        take.end(IsoReason.STOPPED)
        assertEquals("close", events.last())
        take.closed()
        assertEquals("STOPPED:true", events.last())
    }

    @Test fun videoOnlyHasExactlyOneSurfaceAndNeverPreparesRecorder() {
        val targets = captureTargets(null, null, videoOnly = "consumer") { error("no recorder") }
        assertEquals(listOf("consumer"), targets)
        for (file in listOf(null, java.io.File("reserved.mp4"))) {
            val failure = runCatching {
                captureTargets(if (file == null) "preview" else null, file, videoOnly = "consumer") { error("no recorder") }
            }.exceptionOrNull()
            assertEquals(IllegalArgumentException::class.java, failure?.javaClass)
        }
    }

    @Test fun recordingCanAddPreviewWithoutReplacingRecorder() {
        val file = java.io.File("reserved.mp4")
        assertEquals(listOf("encoder", "texture"), captureTargets("texture", file) { "encoder" })
        assertEquals(listOf("encoder"), captureTargets(null, file) { "encoder" })
    }

    @Test(expected = IllegalArgumentException::class)
    fun missingPreviewCannotBecomeImplicitRecording() {
        captureTargets<String>(null, null) { error("must not prepare recorder") }
    }

    private fun record() {
        take.begin()
        take.opened()
        take.configured()
    }
}
