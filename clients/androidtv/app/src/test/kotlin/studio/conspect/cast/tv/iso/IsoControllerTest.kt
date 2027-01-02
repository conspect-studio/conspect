package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.IsoResult
import studio.conspect.cast.tv.iso.camera.MicBuffer
import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.util.ArrayDeque
import java.util.concurrent.RejectedExecutionException

class IsoControllerTest {
    @get:Rule val folder = TemporaryFolder()
    private val disk = ArrayDeque<Runnable>()
    private val exports = ArrayDeque<Runnable>()
    private var rejectExports = false
    private val main = ArrayDeque<Runnable>()
    private val timers = ArrayDeque<Runnable>()
    private var free = 200L * 1024 * 1024
    private var readFails = false
    private var clock = 42L
    private var allowed = true
    private var audioAllowed = true
    private var visible = true
    private var valid = true
    private var covered: () -> Boolean = { true }
    private val store by lazy { IsoClipStore(folder.root, usableBytes = { free }) { _, mic -> valid && mic } }
    private val sessions = mutableListOf<Session>()
    private class Session(val options: IsoStart, val started: () -> Unit, val finished: (IsoResult) -> Unit) {
        var request: IsoReason? = null
        fun finish(reason: IsoReason = IsoReason.STOPPED, finalized: Boolean = true) {
            options.output.writeText("media")
            finished(IsoResult(options.output, reason, finalized))
        }
    }
    private val controller by lazy {
        IsoController({ store }, { check(!readFails); free }, { allowed && (!it || audioAllowed) }, { clock }, { disk.add(it) },
            { if (rejectExports) throw RejectedExecutionException() else exports.add(it) }, { main.add(it) },
            { timers.add(it) }, audioCovered = { covered() }, micOnlyPermitted = { audioAllowed }) { options, started, finished ->
            val session = Session(options, started, finished)
            sessions.add(session)
            object : IsoStop {
                override fun request(reason: IsoReason) { session.request = reason }
                override fun latestPeak() = 345
            }
        }
    }
    private fun drain() {
        while (main.isNotEmpty() || disk.isNotEmpty()) (main.poll() ?: disk.remove()).run()
    }
    private fun start() = controller.start("0", true, { visible })

    private var stops = mutableListOf<IsoReason>()
    private var sharedDone: ((BothResult) -> Unit)? = null
    private lateinit var writerFailed: () -> Unit
    private lateinit var micReleased: () -> Unit
    private lateinit var captureAllowed: () -> Boolean
    private var handoff: ((BothResult) -> Unit)? = null
    private var canDetach = true
    private var retireDeniedMic: () -> Boolean = { false }
    private var cameraClosed = false
    private lateinit var inputs: IsoClipStore.SharedTake
    private var joins = 0
    private fun both(): TakeStops? {
        return controller.startBoth("0", { visible }, BothCapture { camera, take, enabled, started, failed, released, done ->
            check(camera == "0")
            check(enabled())
            inputs = take
            sharedDone = done
            writerFailed = failed
            micReleased = released
            captureAllowed = enabled
            started()
            object : IsoStop {
                override fun cameraClosedCleanly() = cameraClosed
                override fun stopDeniedMicKeepingVideo() = retireDeniedMic()
                override fun request(reason: IsoReason) { stops.add(reason) }
                override fun stopIsoKeepingLive(saved: (BothResult) -> Unit): Boolean {
                    if (!canDetach) return false
                    handoff = saved
                    return true
                }
            }
        })
    }

    private fun finishBoth(released: Boolean = true, ready: Boolean = true, partial: Boolean = false) {
        inputs.video.writeText("picture")
        inputs.audio.writeText("sound")
        val video = IsoResult(inputs.video, IsoReason.STOPPED, true, released)
        val callback = if (partial) handoff else sharedDone
        callback!!(BothResult(video, ready) { v, a, out ->
            joins++
            out.writeText(v.readText() + a.readText())
        })
    }

    @Test fun cameraGrantNoLongerNeededOnlyAfterCleanCameraCloseDuringHandoff() {
        both(); drain(); assertTrue(controller.stopIsoKeepingLive())
        allowed = false
        assertFalse(captureAllowed())
        cameraClosed = true
        controller.permissionsChanged()
        assertTrue(stops.isEmpty() && captureAllowed())
        visible = false; assertFalse(captureAllowed()); visible = true
        finishBoth(partial = true); drain()
        assertTrue(captureAllowed())
        audioAllowed = false; controller.permissionsChanged()
        assertFalse(captureAllowed())
        assertEquals(listOf(IsoReason.PERMISSION_LOST), stops)
        finishBoth(); drain(); assertEquals(IsoOutcome.SAVED, controller.state.outcome)
    }

    @Test fun cameraCloseWithoutHandoffDoesNotRelaxCaptureChecks() {
        both(); drain(); cameraClosed = true; allowed = false
        assertFalse(captureAllowed()); controller.permissionsChanged()
        assertEquals(listOf(IsoReason.PERMISSION_LOST), stops)
    }

    @Test fun outdatedStopsCannotAffectAnotherTakeOrBindToBusyRecorder() {
        val old = checkNotNull(both())
        assertNull(both()); drain()
        old.all(); finishBoth(); drain()
        val next = checkNotNull(both()); drain()
        assertFalse(old.recording())
        old.lastSecondary(); old.all()
        assertTrue(controller.state.recording)
        assertEquals(listOf(IsoReason.STOPPED), stops)
        assertTrue(next.recording())
        old.lastSecondary(); old.all()
        assertEquals(1, stops.size)
        next.lastSecondary(); next.lastSecondary()
        assertEquals(2, stops.size)
        finishBoth(partial = true); finishBoth(); drain()
        assertFalse(controller.busy)
    }

    @Test fun stopRecordingAfterExplicitSharingStopSavesWithoutAReplacementRoute() {
        canDetach = false
        val controls = BothControls(checkNotNull(both()), {}, {}, shareMic = true)
        drain()
        controls.stopMic()
        assertFalse(controls.stopRecording()) // A rejected handoff must not cut surviving video.
        assertTrue(stops.isEmpty() && controller.state.recording)
        controls.stopVideo()
        assertTrue(stops.isEmpty() && controller.state.recording)
        assertTrue(controls.stopRecording())
        assertFalse(controls.stopRecording())
        assertEquals(listOf(IsoReason.STOPPED), stops)
        assertNull(handoff)
        finishBoth(); drain()
        assertEquals(IsoOutcome.SAVED, controller.state.outcome)
        assertEquals(IsoClipStore.Status.COMPLETE, store.list().single().status)
        assertFalse(controls.stopRecording())
        both(); drain()
        assertFalse(controls.stopRecording())
        assertTrue(controller.state.recording)
        controller.stop(); finishBoth(); drain()
    }

    @Test fun lastSecondaryLeavesRecordingAloneButClosesAfterAutomaticHandoff() {
        val controls = checkNotNull(both()); drain()
        controls.lastSecondary()
        assertTrue(stops.isEmpty() && controller.state.recording)
        writerFailed()
        assertFalse(controller.state.recording)
        controls.lastSecondary()
        assertEquals(listOf(IsoReason.STOPPED), stops)
        finishBoth(ready = false, partial = true); finishBoth(); drain()
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertFalse(controller.busy)
    }

    @Test fun confirmedMicCutoffDuringRecordingRequiresFailedFileHandoffAndNeverRestartsAudio() {
        both(); drain()
        var revoked = false
        retireDeniedMic = { revoked = true; true }
        audioAllowed = false
        controller.permissionsChanged()
        assertTrue(revoked && stops.isEmpty() && !controller.state.recording)
        assertFalse(captureAllowed()) // combined predicate stays denied until actual release
        micReleased()
        assertTrue(captureAllowed() && !controller.state.microphone)
        audioAllowed = true; controller.permissionsChanged()
        assertFalse(controller.state.microphone)
        finishBoth(partial = true); drain()
        assertEquals(0, joins)
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertTrue(controller.state.active && stops.isEmpty())
        allowed = false; controller.permissionsChanged()
        assertEquals(listOf(IsoReason.PERMISSION_LOST), stops)
        finishBoth(); drain(); assertFalse(controller.busy)
    }

    @Test fun deniedMicrophoneNeverOverridesCameraLossOrRejectedHandoff() {
        both(); drain()
        retireDeniedMic = { fail("camera already denied"); false }
        allowed = false; audioAllowed = false; controller.permissionsChanged()
        assertEquals(listOf(IsoReason.PERMISSION_LOST), stops)
        finishBoth(ready = false); drain()
        allowed = true; audioAllowed = true; both(); drain()
        retireDeniedMic = { true }
        canDetach = false; audioAllowed = false; controller.permissionsChanged()
        assertEquals(listOf(IsoReason.PERMISSION_LOST, IsoReason.PERMISSION_LOST), stops)
        finishBoth(); drain(); assertEquals(0, joins)
    }

    @Test fun deniedMicDuringSealedDrainCannotPublishEvenIfVideoFinalizes() {
        deniedAfterSeal(published = false)
    }

    @Test fun deniedLiveMicAfterPublicationCannotInvalidateSavedFileOrRestart() {
        deniedAfterSeal(published = true)
    }

    private fun deniedAfterSeal(published: Boolean) {
        val take = checkNotNull(both()); drain()
        val mic = MicBuffer(withIso = true, withLive = true, elapsed = { 0L }) { null }
        val pcm = ShortArray(960) { 12 }
        val controls = BothControls(take, {}, mic::stopLive, shareMic = true)
        retireDeniedMic = {
            mic.stop(IsoReason.PERMISSION_LOST)
            controls.stopMic()
            controls.videoRequested
        }
        assertTrue(mic.start() && mic.offer(pcm, pcm.size))
        assertTrue(controls.stopRecording())
        assertEquals(960L, mic.sealIso())
        if (published) {
            assertEquals(960, mic.pollIso(pcm)?.count)
            mic.stopIso()
            finishBoth(partial = true); drain()
            assertEquals(IsoOutcome.SAVED, controller.state.outcome)
            assertNotNull(controller.state.clipId)
        }
        val id = controller.state.clipId
        assertTrue(mic.liveAllowed())
        audioAllowed = false
        repeat(2) { controller.permissionsChanged() }
        assertFalse(controls.micRequested)
        assertTrue(controls.videoRequested && stops.isEmpty())
        assertTrue(controller.state.microphone) // Not proof of sensor release yet.
        audioAllowed = true; controller.permissionsChanged()
        assertFalse(mic.liveAllowed() || mic.offer(pcm, pcm.size))
        assertNull(mic.poll(pcm)); assertNull(mic.pollIso(pcm))
        if (!published) {
            assertEquals(IsoReason.PERMISSION_LOST, mic.isoReason)
            writerFailed()
            finishBoth(partial = true); drain()
        }
        micReleased()
        assertFalse(controller.state.microphone)
        assertTrue(controller.state.active && stops.isEmpty())
        val expected = if (published) IsoOutcome.SAVED else IsoOutcome.FAILED
        assertEquals(expected, controller.state.outcome)
        assertEquals(id, controller.state.clipId)
        controls.stopVideo()
        assertEquals(listOf(IsoReason.STOPPED), stops)
        sharedDone!!(BothResult(IsoResult(inputs.video, IsoReason.STOPPED, true), false) { _, _, _ -> fail() })
        drain()
        assertFalse(controller.busy)
        assertEquals(expected, controller.state.outcome)
        assertEquals(id, controller.state.clipId)
        assertEquals(if (published) 1 else 0, joins)
    }

    @Test fun confirmedAudioReleaseBeforePublicationLeavesOnlyVideoPermissionRequired() {
        both(); drain(); assertTrue(controller.stopIsoKeepingLive())
        micReleased(); micReleased()
        audioAllowed = false; controller.permissionsChanged()
        assertTrue(captureAllowed() && stops.isEmpty())
        finishBoth(partial = true); drain()
        assertEquals(IsoOutcome.SAVED, controller.state.outcome)
        assertFalse(controller.state.microphone)
        visible = false; assertFalse(captureAllowed())
        visible = true; allowed = false; controller.permissionsChanged()
        assertFalse(captureAllowed())
        assertEquals(listOf(IsoReason.PERMISSION_LOST), stops)
        finishBoth(); drain(); assertFalse(controller.busy)
    }

    @Test fun microphoneMayCloseAfterSaveButNeverChangesTheNextTake() {
        both(); drain(); assertTrue(controller.stopIsoKeepingLive())
        finishBoth(partial = true); drain()
        assertTrue(controller.state.microphone)
        val late = micReleased
        late(); assertFalse(controller.state.microphone)
        audioAllowed = false; controller.permissionsChanged()
        assertTrue(stops.isEmpty() && captureAllowed())
        controller.stop(); finishBoth(); drain()
        audioAllowed = true; both(); drain(); assertTrue(controller.stopIsoKeepingLive())
        late(); assertTrue(controller.state.microphone)
        audioAllowed = false; controller.permissionsChanged()
        assertFalse(captureAllowed())
        assertEquals(listOf(IsoReason.STOPPED, IsoReason.PERMISSION_LOST), stops)
        finishBoth(ready = false); drain()
    }

    @Test fun prematureReleaseCannotRelaxAnActiveRecordingGrant() {
        both(); drain(); micReleased()
        assertTrue(controller.state.microphone && controller.state.recording)
        audioAllowed = false; controller.permissionsChanged()
        assertFalse(captureAllowed())
        assertEquals(listOf(IsoReason.PERMISSION_LOST), stops)
        finishBoth(ready = false); drain()
    }

    @Test fun brokenWriterStopsOnlyRecordingAndNeverPublishesSilentFallback() {
        both(); drain(); writerFailed()
        assertTrue(stops.isEmpty())
        assertFalse(controller.state.recording)
        assertTrue(controller.busy && controller.state.active)
        writerFailed()
        finishBoth(partial = true); drain() // Even a later optimistic result cannot override the fault.
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertEquals(0, joins)
        assertTrue(store.list().isEmpty() && controller.busy && stops.isEmpty())
        controller.foregroundLost(); finishBoth(); drain()
        assertEquals(listOf(IsoReason.FOREGROUND_LOST), stops)
        assertFalse(controller.busy)
    }

    @Test fun rejectedWriterFaultHandoffStopsOnceAndIgnoresOldSignal() {
        both(); drain(); canDetach = false
        val stale = writerFailed
        stale(); stale(); finishBoth(); drain()
        assertEquals(listOf(IsoReason.ERROR), stops)
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertEquals(0, joins)
        both(); drain(); stale()
        assertTrue(controller.state.recording)
        controller.stop(); finishBoth(); drain()
        assertEquals(IsoOutcome.SAVED, controller.state.outcome)
    }

    @Test fun failureDuringSealDoesNotRevokeHealthySecondaryConsumers() {
        both(); drain(); assertTrue(controller.stopIsoKeepingLive())
        writerFailed(); finishBoth(partial = true); drain()
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertTrue(controller.busy && stops.isEmpty())
        assertEquals(0, joins)
        controller.stop(); finishBoth(); drain()
        assertFalse(controller.busy)
    }

    @Test fun isoFirstPublishesOnceAndKeepsControllerUntilLiveEnds() {
        both(); drain()
        assertTrue(controller.stopIsoKeepingLive())
        assertFalse(controller.stopIsoKeepingLive())
        assertFalse(controller.state.recording)
        timers.remove().run(); drain()
        assertTrue(stops.isEmpty())
        finishBoth(partial = true); drain()
        val clip = store.list().single()
        assertEquals(IsoClipStore.Status.COMPLETE, clip.status)
        assertEquals(clip.id, controller.state.clipId)
        assertTrue(controller.busy && controller.state.active && !controller.state.stopping)
        start(); drain(); assertTrue(sessions.isEmpty())
        controller.foregroundLost()
        assertEquals(listOf(IsoReason.FOREGROUND_LOST), stops)
        sharedDone!!(BothResult(IsoResult(inputs.video, IsoReason.ERROR, false), false) { _, _, _ -> fail() })
        drain()
        assertFalse(controller.busy)
        assertEquals(IsoOutcome.SAVED, controller.state.outcome)
        assertEquals(1, joins)
        assertEquals(clip, store.list().single())
    }

    @Test fun stopAllWhileHandoffIsPublishingDoesNotDiscardOrRaceTheMux() {
        both(); drain()
        assertTrue(controller.stopIsoKeepingLive())
        finishBoth(partial = true)
        controller.cancel()
        finishBoth()
        assertTrue(controller.busy)
        drain()
        assertFalse(controller.busy)
        assertEquals(1, joins)
        assertEquals(IsoOutcome.SAVED, controller.state.outcome)
        assertEquals(listOf(IsoReason.CANCELLED), stops)
    }

    @Test fun rejectedHandoffLeavesBothActiveAndOrdinaryStopAvailable() {
        assertFalse(controller.stopIsoKeepingLive())
        both(); drain(); canDetach = false
        assertFalse(controller.stopIsoKeepingLive())
        assertTrue(controller.state.recording)
        controller.stop(); finishBoth(); drain()
        assertEquals(IsoOutcome.SAVED, controller.state.outcome)
    }

    @Test fun terminalClosureBeforeHandoffCannotLeaveControllerBusyOrResurrectIt() {
        both(); drain(); assertTrue(controller.stopIsoKeepingLive())
        controller.permissionsChanged()
        allowed = false; controller.permissionsChanged()
        assertEquals(listOf(IsoReason.PERMISSION_LOST), stops)
        finishBoth(ready = false); drain()
        assertFalse(controller.busy)
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        finishBoth(partial = true); drain()
        assertEquals(0, joins)
        assertTrue(store.list().isEmpty())
    }

    @Test fun bothOwnsLibraryThroughReleaseAndPublishesOnlyCombinedBytes() {
        both(); drain()
        assertTrue(controller.state.recording && controller.state.microphone)
        start(); drain()
        assertTrue(sessions.isEmpty())
        controller.stop()
        assertEquals(listOf(IsoReason.STOPPED), stops)
        finishBoth(); finishBoth()
        assertTrue(controller.busy)
        assertEquals(0, joins)
        drain()
        assertEquals(1, joins)
        assertEquals(IsoOutcome.SAVED, controller.state.outcome)
        assertEquals("picturesound", store.playbackFile(inputs.id).readText())
        assertFalse(inputs.video.exists() || inputs.audio.exists())
    }

    @Test fun bothReportsMeasuredFreeBytesNotTheReducedRecordingBudget() {
        both(); drain()
        free = IsoCapacity.STOP_AT + 240_000_000L
        timers.remove().run(); drain()
        assertEquals(free, controller.freshFreeBytes())
        val initial = IsoCapacity.STOP_AT + (240_000_000L - IsoCapacity.HEADROOM) / 2
        assertEquals(initial, controller.freshStorage()?.budgetBytes)
        java.io.RandomAccessFile(inputs.video, "rw").use { it.setLength(6_000_000) }
        java.io.RandomAccessFile(inputs.audio, "rw").use { it.setLength(2_000_000) }
        free -= 8_000_000
        timers.remove().run(); drain()
        assertEquals(free, controller.freshStorage()?.freeBytes)
        assertEquals(initial - 8_000_000, controller.freshStorage()?.budgetBytes)
        clock += 3001
        assertNull(controller.freshStorage())
    }

    @Test fun bothWatchReservesGrowingCopyAndFinalizesLowSpace() {
        both(); drain()
        canDetach = false // No live consumer left: the ordinary Stop is still mandatory.
        java.io.RandomAccessFile(inputs.video, "rw").use { it.setLength(20L * 1024 * 1024) }
        free = IsoCapacity.RESERVE + 30L * 1024 * 1024
        timers.remove().run(); drain()
        assertEquals(listOf(IsoReason.STOPPED), stops)
        finishBoth(); drain()
        assertEquals(IsoClipStore.Status.LOW_SPACE, store.list().single().status)
    }

    @Test fun lowSpaceSealsRecordingButKeepsApprovedLiveConsumers() {
        both(); drain()
        java.io.RandomAccessFile(inputs.video, "rw").use { it.setLength(20L * 1024 * 1024) }
        free = IsoCapacity.RESERVE + 30L * 1024 * 1024
        timers.remove().run(); drain()
        assertTrue(stops.isEmpty())
        assertFalse(controller.state.recording)
        assertNotNull(handoff)
        finishBoth(partial = true); drain()
        assertEquals(IsoClipStore.Status.LOW_SPACE, store.list().single().status)
        assertEquals(IsoOutcome.INTERRUPTED, controller.state.outcome)
        assertTrue(controller.state.active && controller.busy)
        controller.stop(); finishBoth(); drain()
        assertEquals(listOf(IsoReason.STOPPED), stops)
        assertEquals(1, joins)
        assertFalse(controller.busy)
    }

    @Test fun stalledDiskStopsIsoWithoutWaitingOrStoppingLiveAndIgnoresLateCapacity() {
        both(); drain()
        timers.remove().run()
        assertEquals(1, disk.size)
        clock += 3001
        timers.remove().run()
        assertNotNull(handoff)
        assertFalse(controller.state.recording)
        assertTrue(stops.isEmpty())
        finishBoth(partial = true); drain()
        assertEquals(IsoClipStore.Status.INTERRUPTED, store.list().single().status)
        assertTrue(controller.state.active && controller.busy)
        controller.foregroundLost(); finishBoth(); drain()
        assertEquals(listOf(IsoReason.FOREGROUND_LOST), stops)
        assertFalse(controller.busy)
        assertEquals(1, joins)
    }

    @Test fun unreadableDiskAndFailedMuxDoNotInvalidateLiveStop() {
        both(); drain(); readFails = true
        timers.remove().run(); drain()
        assertTrue(stops.isEmpty())
        assertNotNull(handoff)
        finishBoth(ready = false, partial = true); drain()
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertTrue(controller.state.active && controller.busy)
        allowed = false; controller.permissionsChanged()
        finishBoth(ready = false); drain()
        assertEquals(listOf(IsoReason.PERMISSION_LOST), stops)
        assertEquals(0, joins)
        assertFalse(controller.busy)
    }

    @Test fun bothCancellationBeforeAndAfterOpeningNeverRecoversBytes() {
        both(); controller.cancel(); drain()
        assertNull(sharedDone)
        assertEquals(IsoOutcome.CANCELLED, controller.state.outcome)
        both(); drain(); controller.cancel(); finishBoth(); drain()
        assertEquals(listOf(IsoReason.CANCELLED), stops)
        assertEquals(IsoOutcome.CANCELLED, controller.state.outcome)
        assertFalse(inputs.video.parentFile!!.exists())
        assertTrue(store.recover().isEmpty() && store.incompleteIds().isEmpty())
        assertEquals(0, joins)
    }

    @Test fun bothReleaseOrAudioFailureNeverPublishesSilentFallback() {
        both(); drain(); controller.stop(); finishBoth(released = false); drain()
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        both(); drain(); controller.foregroundLost(); finishBoth(ready = false); drain()
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertEquals(listOf(IsoReason.STOPPED, IsoReason.FOREGROUND_LOST), stops)
        assertTrue(store.list().isEmpty())
        assertEquals(0, joins)
        assertTrue(store.recover().isEmpty())
        assertEquals(2, store.incompleteIds().size)
    }

    @Test fun bothLatePermissionDenialCannotOpenOrPublish() {
        both(); allowed = false; drain()
        assertNull(sharedDone)
        assertFalse(controller.busy)
        assertTrue(store.recover().isEmpty() && store.incompleteIds().isEmpty())
    }

    @Test fun bothFailedMuxRetainsInputsForExplicitDeletion() {
        both(); drain(); controller.stop()
        inputs.video.writeText("video")
        inputs.audio.writeText("mic")
        sharedDone!!(BothResult(IsoResult(inputs.video, IsoReason.STOPPED, true), true) { _, _, out ->
            out.writeText("partial")
            error("encoder failed")
        })
        drain()
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertTrue(store.list().isEmpty())
        assertEquals(listOf(inputs.id), store.incompleteIds())
        assertTrue(inputs.audio.exists() && inputs.video.exists())
        assertTrue(store.delete(inputs.id))
        assertFalse(inputs.video.parentFile!!.exists())
    }

    @Test fun liveTelemetryIsScopedToTakeAndExpiresWithoutWatchUpdates() {
        start()
        drain()
        assertNull(controller.latestPeak())
        sessions.single().started()
        assertEquals(345, controller.latestPeak())
        assertNull(controller.freshFreeBytes())
        timers.remove().run()
        drain()
        assertEquals(free, controller.freshFreeBytes())
        clock += 4000
        assertNull(controller.freshFreeBytes())
        allowed = false
        assertNull(controller.latestPeak())
        allowed = true
        controller.stop()
        assertNull(controller.latestPeak())
        sessions.single().finish()
        drain()
        controller.start("0", false, { visible })
        drain()
        sessions.last().started()
        assertNull(controller.latestPeak())
        assertNull(controller.freshFreeBytes())
    }

    @Test fun startupRecoveryRunsOnceAndLibraryFailureRestoresIdleState() {
        val pending = store.reserve(true, 1)
        pending.file.writeText("media")
        val states = mutableListOf<IsoState>()
        val unsubscribe = controller.observe { states.add(it) }
        drain()
        assertEquals(pending.id, store.list().single().id)
        val later = store.reserve(true, 1)
        later.file.writeText("media")
        controller.library<Unit>({ error("destination unavailable") }) { assertTrue(it.isFailure) }
        drain()
        assertEquals(listOf(false, true, false), states.map { it.busy })
        unsubscribe()
        controller.library({ it.list() }) { assertEquals(pending.id, it.getOrThrow().single().id) }
        drain()
        assertEquals(3, states.size)
        assertTrue(later.file.exists())
    }

    private fun rawTake(text: String = "raw bytes"): IsoClipStore.Reservation {
        drain()
        val take = store.reserve(true, 1)
        take.file.writeText(text)
        valid = false
        assertNull(store.publish(take.id))
        valid = true
        return take
    }

    /** [drain] never runs [exports]: an undrained transfer stands for a provider that does not return. */
    private fun stalledExport(id: String, out: ByteArrayOutputStream = ByteArrayOutputStream(),
        done: (Result<Unit>) -> Unit = {}) {
        controller.export({ it.openNeedsRepair(id) }, { it.copyTo { out } }, done)
        drain()
        assertEquals(1, exports.size)
    }

    @Test fun rigReservesAndPublishesWhileAnExportDestinationIsStalled() {
        val raw = rawTake()
        val out = ByteArrayOutputStream()
        var exported: Result<Unit>? = null
        stalledExport(raw.id, out) { exported = it }

        var reserved: IsoClipStore.Reservation? = null
        controller.reserveForRig(true) { reserved = it.getOrThrow() }
        drain()
        val take = checkNotNull(reserved)
        take.file.writeText("media")
        var published: IsoClipStore.Clip? = null
        controller.publishForRig(take.id, clean = true) { published = it.getOrThrow() }
        drain()
        assertEquals(take.id, published?.id)
        assertNull(exported)
        assertTrue(controller.busy)

        exports.remove().run()
        drain()
        assertTrue(checkNotNull(exported).isSuccess)
        assertEquals("raw bytes", out.toString())
        assertEquals(9L, store.needsRepairBytes(raw.id))
        assertFalse(controller.busy)
    }

    @Test fun stalledExportExcludesDeleteSecondExportAndStandaloneTake() {
        val raw = rawTake()
        val states = mutableListOf<Boolean>()
        controller.observe { states.add(it.busy) }
        stalledExport(raw.id)
        val refused = mutableListOf<Boolean>()
        controller.library({ it.delete(raw.id) }) { refused.add(it.isFailure) }
        controller.export({ it.openNeedsRepair(raw.id) }, { it.copyTo { fail(); ByteArrayOutputStream() } }) { refused.add(it.isFailure) }
        start()
        assertEquals(listOf(true, true), refused)
        drain()
        assertTrue(sessions.isEmpty())
        assertEquals(1, exports.size)
        assertEquals(9L, store.needsRepairBytes(raw.id))
        exports.remove().run()
        drain()
        assertEquals(listOf(false, true, false), states)
        var deleted = false
        controller.library({ it.delete(raw.id) }) { deleted = it.getOrThrow() }
        drain()
        assertTrue(deleted)
    }

    @Test fun recoveryPrecedesExportAndNeverClaimsTheRigReservation() {
        val old = store.reserve(true, 1)
        old.file.writeText("media")
        var source: IsoClipStore.ExportSource? = null
        controller.export({ clips -> clips.openPublished(clips.list().single()).also { source = it } },
            { it.copyTo { ByteArrayOutputStream() } }) { assertTrue(it.isSuccess) }
        var reserved: IsoClipStore.Reservation? = null
        controller.reserveForRig(true) { reserved = it.getOrThrow() }
        drain()
        assertEquals(old.id, source?.file?.parentFile?.name)
        checkNotNull(reserved).file.writeText("live")
        exports.remove().run()
        drain()
        assertEquals("live", checkNotNull(reserved).file.readText())
        assertEquals(listOf(old.id), store.list().map { it.id })
    }

    @Test fun everyExportFailureClosesTheSourceKeepsTheTakeAndRestoresIdle() {
        val raw = rawTake()
        val brokenWrite = object : ByteArrayOutputStream() {
            override fun write(b: ByteArray, off: Int, len: Int) { throw IOException("write") }
        }
        val brokenClose = object : ByteArrayOutputStream() { override fun close() { throw IOException("close") } }
        val transfers = mapOf<String, (IsoClipStore.ExportSource) -> Unit>(
            "inspect" to { _ -> error("inspect") },
            "open" to { it.copyTo { throw IOException("open") } },
            "write" to { it.copyTo { brokenWrite } },
            "close" to { it.copyTo { brokenClose } },
            "rejected" to { _ -> fail("rejected transfer ran") },
        )
        for ((name, transfer) in transfers) {
            rejectExports = name == "rejected"
            lateinit var source: IsoClipStore.ExportSource
            var result: Result<Unit>? = null
            controller.export({ clips -> clips.openNeedsRepair(raw.id).also { source = it } }, transfer) { result = it }
            drain()
            exports.poll()?.run()
            drain()
            assertTrue(name, checkNotNull(result).isFailure)
            assertFalse(name, controller.busy)
            assertThrows(name, IOException::class.java) { source.copyTo { ByteArrayOutputStream() } }
            assertEquals(name, 9L, store.needsRepairBytes(raw.id))
        }
        rejectExports = false
        var missing: Result<Unit>? = null
        controller.export({ it.openNeedsRepair("00000000-0000-4000-8000-000000000000") },
            { _ -> fail("transfer without a source") }) { missing = it }
        drain()
        assertTrue(checkNotNull(missing).isFailure && exports.isEmpty() && !controller.busy)
    }

    @Test fun shortCopyIsAFailureNotAnExport() {
        val raw = rawTake()
        var result: Result<Unit>? = null
        controller.export({ clips -> clips.openNeedsRepair(raw.id).also { it.file.writeText("raw") } },
            { it.copyTo { ByteArrayOutputStream() } }) { result = it }
        drain(); exports.remove().run(); drain()
        assertTrue(checkNotNull(result).isFailure)
        assertFalse(controller.busy)
    }

    @Test fun recoveryPrecedesReservationAndLibraryCannotRaceWithTake() {
        val old = store.reserve(true, 1)
        old.file.writeText("media")
        start()
        start()
        drain()
        assertEquals(old.id, store.list().single().id)
        val session = sessions.single()
        session.started()
        assertEquals(42L, controller.state.startedAtMillis)
        var rejected = false
        controller.library({ fail() }) { rejected = it.isFailure }
        assertTrue(rejected)
        controller.stop()
        assertFalse(session.options.isForeground())
        session.finish()
        assertTrue(controller.busy)
        drain()
        assertEquals(IsoOutcome.SAVED, controller.state.outcome)
        assertEquals(IsoClipStore.Status.COMPLETE, store.list().single { it.id == controller.state.clipId }.status)
        assertEquals(2, store.list().size)
        controller.library({ it.list() }) { assertEquals(2, it.getOrThrow().size) }
        start()
        drain()
        assertEquals(1, sessions.size)
    }

    @Test fun cancellationInvalidatesReservationAndDiscardsEvenValidFinalizedMedia() {
        start()
        controller.cancel()
        drain()
        assertTrue(sessions.isEmpty())
        start()
        drain()
        controller.cancel()
        val session = sessions.single()
        session.started()
        assertFalse(controller.state.recording)
        session.finish(IsoReason.CANCELLED)
        drain()
        assertEquals(IsoOutcome.CANCELLED, controller.state.outcome)
        assertTrue(store.recover().isEmpty())
        assertTrue(store.list().isEmpty())
        assertTrue(store.incompleteIds().isEmpty())
        assertFalse(session.options.output.exists())
    }

    @Test fun accessCheckedBeforeAndAfterReservationAndDuringRecording() {
        visible = false
        start()
        visible = true
        assertFalse(controller.busy)
        start()
        allowed = false
        drain()
        assertTrue(sessions.isEmpty())
        allowed = true
        start()
        drain()
        allowed = false
        controller.permissionsChanged()
        assertEquals(IsoReason.PERMISSION_LOST, sessions.single().request)
        sessions.single().finish(IsoReason.PERMISSION_LOST)
        drain()
        assertEquals(IsoOutcome.INTERRUPTED, controller.state.outcome)
        assertEquals(IsoClipStore.Status.INTERRUPTED, store.list().single().status)
    }

    @Test fun reservationKeepsOriginalDisplayRotationAcrossBusyStartsAndResetsForNextTake() {
        for (turn in listOf(1, 3, 2, 0)) {
            controller.start("0", true, { visible }, displayRotation = turn)
            controller.start("0", true, { visible }, displayRotation = (turn + 1) % 4)
            drain()
            val current = sessions.last()
            assertEquals(turn, current.options.displayRotation)
            controller.foregroundLost()
            current.finish(IsoReason.FOREGROUND_LOST)
            drain()
            assertFalse(controller.busy)
        }
        assertEquals(listOf(1, 3, 2, 0), sessions.map { it.options.displayRotation })
    }

    @Test fun staleCallbacksCannotPublishOrStopAnotherTake() {
        start()
        drain()
        val old = sessions.single()
        controller.foregroundLost()
        assertEquals(IsoReason.FOREGROUND_LOST, old.request)
        old.finish(IsoReason.FOREGROUND_LOST)
        old.finished(IsoResult(old.options.output, IsoReason.ERROR, false))
        drain()
        assertEquals(IsoOutcome.INTERRUPTED, controller.state.outcome)
        start()
        drain()
        old.started()
        old.finished(IsoResult(old.options.output, IsoReason.STOPPED, true))
        drain()
        assertFalse(controller.state.recording)
        assertTrue(controller.state.active)
        assertNull(sessions.last().request)
    }

    @Test fun uncertainReleaseNeverPublishesOrDeletesEvenWhenNativeStopSucceeded() {
        start()
        drain()
        val session = sessions.single()
        val file = session.options.output
        file.writeText("media")
        session.finished(IsoResult(file, IsoReason.ERROR, true, releaseConfirmed = false))
        drain()
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertNull(controller.state.clipId)
        assertTrue(store.list().isEmpty())
        assertTrue(store.incompleteIds().isEmpty())
        assertEquals("media", file.readText())
        // Simulate a new process, after the previous process no longer owns the descriptor.
        assertEquals(IsoClipStore.Status.RECOVERED, store.recover().single().status)
    }

    @Test fun explicitDiscardStillUnlinksPendingNameWhenReleaseIsUncertain() {
        start()
        drain()
        val session = sessions.single()
        val file = session.options.output
        file.writeText("media")
        controller.cancel()
        session.finished(IsoResult(file, IsoReason.ERROR, true, releaseConfirmed = false))
        drain()
        assertEquals(IsoOutcome.CANCELLED, controller.state.outcome)
        assertFalse(file.exists())
        assertTrue(store.recover().isEmpty())
    }

    @Test fun invalidMediaNeverReportsSavedAndUnfinalizedValidMediaIsInterrupted() {
        start()
        drain()
        valid = false
        sessions.single().finish()
        drain()
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertNull(controller.state.clipId)
        assertEquals(1, store.incompleteIds().size)
        valid = true
        start()
        drain()
        sessions.last().finish(finalized = false)
        drain()
        assertEquals(IsoOutcome.INTERRUPTED, controller.state.outcome)
        assertEquals(store.list().single().id, controller.state.clipId)
    }

    @Test fun staleReservationNeverStartsCameraAndReleasesEmptyPendingTake() {
        start()
        while (disk.isNotEmpty()) disk.remove().run()
        clock += 3000
        drain()
        assertTrue(sessions.isEmpty())
        assertFalse(controller.busy)
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        assertTrue(store.recover().isEmpty() && store.incompleteIds().isEmpty())
        start()
        drain()
        assertEquals(1, sessions.size)
    }

    @Test fun delayedFirstWatchCannotStartANewDeadline() {
        start()
        drain()
        val session = sessions.single()
        session.started()
        clock += 3000
        timers.remove().run()
        assertEquals(IsoReason.STOPPED, session.request)
        assertTrue(disk.isEmpty() && timers.isEmpty())
        session.finish()
        drain()
        assertEquals(IsoClipStore.Status.INTERRUPTED, store.list().single().status)
    }

    @Test fun progressWithoutFreshCapacityCannotExtendDeadline() {
        start()
        drain()
        val session = sessions.single()
        session.started()
        clock += 1000
        timers.remove().run()
        drain()
        assertEquals(free, controller.freshFreeBytes())
        clock += 2000
        timers.remove().run()
        assertNull(session.request)
        disk.remove().run()
        clock += 1000
        main.remove().run()
        assertEquals(IsoReason.STOPPED, session.request)
        assertNull(controller.freshFreeBytes())
        session.finish()
        drain()
        assertEquals(IsoClipStore.Status.INTERRUPTED, store.list().single().status)
    }

    @Test fun stalledCapacityReadStopsCaptureWithoutQueuingMoreReadsOrClaimingLowSpace() {
        start()
        drain()
        val session = sessions.single()
        session.started()
        timers.remove().run()
        assertEquals(1, disk.size)
        repeat(2) {
            clock += 1000
            assertEquals(1, timers.size)
            timers.remove().run()
            assertNull(session.request)
            assertEquals(1, disk.size)
        }
        clock += 1000
        timers.remove().run()
        assertEquals(IsoReason.STOPPED, session.request)
        assertFalse(session.options.isForeground())
        assertTrue(timers.isEmpty())
        session.finish()
        assertTrue(controller.busy)
        drain()
        assertEquals(IsoOutcome.INTERRUPTED, controller.state.outcome)
        assertEquals(IsoClipStore.Status.INTERRUPTED, store.list().single().status)
        assertTrue(timers.isEmpty())
    }

    @Test fun lateCapacityReplyCannotRenewWatchOrTurnAnInterruptionIntoSuccess() {
        start()
        drain()
        val session = sessions.single()
        session.started()
        timers.remove().run()
        clock += 4000
        drain()
        assertEquals(IsoReason.STOPPED, session.request)
        session.finish()
        drain()
        start()
        drain()
        timers.remove().run() // expired callback from the prior take
        assertNull(sessions.last().request)
        assertTrue(disk.isEmpty())
        assertEquals(1, timers.size)
        assertEquals(IsoClipStore.Status.INTERRUPTED, store.list().single().status)
    }

    @Test fun missingOrUnverifiableAudioIsPlayableButNotComplete() {
        for (fail in listOf(false, true)) {
            covered = { if (fail) throw java.io.IOException() else false }
            start()
            drain()
            sessions.last().finish()
            drain()
            assertEquals(IsoOutcome.INTERRUPTED, controller.state.outcome)
            val id = checkNotNull(controller.state.clipId)
            assertEquals(IsoClipStore.Status.INTERRUPTED, store.list().single { it.id == id }.status)
            assertEquals("media", store.playbackFile(id).readText())
        }
        assertTrue(store.incompleteIds().isEmpty())
    }

    @Test fun unreadableCapacityDoesNotInventLowSpace() {
        start()
        drain()
        val session = sessions.single()
        session.started()
        readFails = true
        timers.remove().run()
        drain()
        assertEquals(IsoReason.STOPPED, session.request)
        session.finish()
        drain()
        assertEquals(IsoClipStore.Status.INTERRUPTED, store.list().single().status)
    }

    @Test fun manualStopWinsAgainstOverdueCapacityRead() {
        start()
        drain()
        val session = sessions.single()
        session.started()
        timers.remove().run()
        controller.stop()
        clock += 4000
        timers.remove().run()
        session.finish()
        drain()
        assertTrue(timers.isEmpty())
        assertEquals(IsoClipStore.Status.COMPLETE, store.list().single().status)
    }

    @Test fun spaceMonitorStopsAboveReserveAndReleasesGateAfterFailedReservation() {
        free = 65L * 1024 * 1024
        start()
        drain()
        assertFalse(controller.busy)
        assertEquals(IsoOutcome.FAILED, controller.state.outcome)
        free *= 3
        start()
        drain()
        sessions.single().started()
        free = 65L * 1024 * 1024
        timers.remove().run()
        drain()
        assertEquals(IsoReason.STOPPED, sessions.single().request)
        sessions.single().finish()
        drain()
        assertEquals(IsoOutcome.INTERRUPTED, controller.state.outcome)
        assertTrue(controller.state.message.contains("space"))
    }
}
