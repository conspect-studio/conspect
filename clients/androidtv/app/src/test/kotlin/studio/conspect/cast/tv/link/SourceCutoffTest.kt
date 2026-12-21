package studio.conspect.cast.tv.link

import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.iso.BothControls
import studio.conspect.cast.tv.iso.TakeStops
import studio.conspect.cast.tv.iso.camera.FrameHandoff
import studio.conspect.cast.tv.iso.camera.LiveOptIn
import studio.conspect.cast.tv.iso.camera.MicBuffer
import studio.conspect.cast.tv.iso.camera.MicChunk
import studio.conspect.cast.tv.link.SourceDecision.*
import studio.conspect.cast.tv.link.SourceTrack.*

/** Offline composition of Web #770/#773 comparisons with Android's local stop controls.
 * Synthetic frame tokens only. No grant verifier, sensor, transport or proof of receiver cutoff. */
class SourceCutoffTest {
    private val key = SourceBinding("s1", "proof_a", "tenant_a", "device_a", "instance_a", "object_a",
        "grant_a", "epoch_1", "dest_a", "rev_1", "gen_1", "publish", "camera_a", "mic_a")
    private val yes = TrackChoice(true, true)
    private val scope = SourceGeneration(key)
    private val audio = MicBuffer(withIso = true, elapsed = { 0L }) { null }
    private val cuts = mutableListOf<String>()
    private val video = LiveOptIn()
    private val pending = mutableListOf<() -> Unit>()
    private val borrowed = mutableListOf<Int>()
    private val admitted = mutableListOf<Int>()
    private val closed = mutableListOf<Int>()
    private var duringBorrow: () -> Unit = {}
    private inner class Token(val id: Int) : AutoCloseable {
        override fun close() { closed.add(id) }
    }
    private val frames = FrameHandoff<Token>(video, { pending.add(it) }) { frame ->
        borrowed.add(frame.id)
        duringBorrow()
        // A consumer already holding a token must independently check before output.
        if (video.acceptingFrames && scope.callback(key, CAMERA, yes) == ACCEPTED) admitted.add(frame.id)
    }
    private val controls = BothControls(
        TakeStops({ error("unexpected ISO stop") }, { cuts.add("last") }, { error("unexpected stop all") }),
        { video.stop(); cuts.add("video") }, { audio.stopLive(); cuts.add("mic") }, shareMic = true,
    )

    private fun start() {
        assertEquals(ACCEPTED, scope.approveLocal(key, yes, yes))
        for (track in SourceTrack.entries) assertEquals(ACCEPTED, scope.startLocal(key, track, yes))
        video.claim()
        video.activate()
        assertTrue(audio.start())
        assertTrue(audio.offer(shortArrayOf(11), 1))
    }

    private val cutoff = ComparisonCutoff(key, scope, controls)

    // A successful poll transfers samples to caller-owned memory. Purging the
    // latest slot cannot recall them. Model the final check at local admission.
    private fun borrowPcm(interleave: () -> Unit): List<Int> {
        val out = ShortArray(960)
        val accepted = mutableListOf<Int>()
        try {
            assertEquals(MicChunk(0, 1), audio.poll(out))
            assertEquals(11, out[0].toInt())
            interleave()
            assertEquals(11, out[0].toInt())
            if (scope.callback(key, MIC, yes) == ACCEPTED && audio.liveAllowed()) accepted.add(out[0].toInt())
        } finally {
            out.fill(0)
        }
        return accepted
    }

    @Test fun cameraOnlyCutoffStillAdmitsBorrowedMic() {
        start()
        assertEquals(listOf(11), borrowPcm { assertEquals(STOPPED, cutoff.stop(key, CAMERA)) })
        assertEquals(listOf("video"), cuts)
        assertEquals(STOPPED, cutoff.stop(key, MIC))
        checkPrivateContinuation()
    }

    @Test fun localMicCutoffBlocksBorrowedPcmEvenBeforeAuthorityChanges() {
        start()
        assertTrue(borrowPcm {
            controls.stopMic()
            assertEquals(ACCEPTED, scope.callback(key, MIC, yes))
        }.isEmpty())
        assertEquals(listOf("mic"), cuts)
        assertTrue(video.acceptingFrames)
        checkPrivateContinuation()
    }

    @Test fun authorityDenialBlocksBorrowedPcmEvenBeforeLocalCutoff() {
        start()
        assertTrue(borrowPcm {
            assertEquals(DENIED, scope.callback(key, MIC, TrackChoice(false, true)))
            assertTrue(audio.liveAllowed())
        }.isEmpty())
        assertEquals(DENIED, scope.startLocal(key, MIC, yes))
        assertEquals(ACCEPTED, scope.callback(key, CAMERA, yes))
        controls.stopMic()
        checkPrivateContinuation()
    }

    @Test fun replacementMicApprovalCannotAdmitPcmBorrowedByOldGeneration() {
        start()
        val fresh = key.copy(session = "s2", revokeGeneration = "gen_2")
        assertTrue(borrowPcm {
            // Delay local cutoff to isolate the original binding check.
            assertEquals(STOPPED, scope.advance(2, trusted = true))
            assertEquals(ACCEPTED, scope.approveLocal(fresh, yes, yes))
            assertEquals(ACCEPTED, scope.startLocal(fresh, MIC, yes))
            assertTrue(audio.liveAllowed())
        }.isEmpty())
        controls.stopSharing()
        assertEquals(ACCEPTED, scope.callback(fresh, MIC, yes))
        checkPrivateContinuation()
    }

    // Feed decisions belong to the lineage, not to a per-submission command handler.
    // A feed gap is not a stale session command. Denial here retires both tracks.
    private fun advance(next: Long) = scope.advance(next, trusted = true).also { controls.stopSharing() }

    @Test fun staleCameraStopAndCurrentMicStopPreserveVideoUntilMatchingCameraCutoff() {
        start()
        frames.offer(Token(1))
        assertEquals(DENIED, cutoff.stop(key.copy(cameraResource = "other_camera"), CAMERA))
        assertEquals(STOPPED, cutoff.stop(key, MIC))
        pending.removeAt(0).invoke()
        assertEquals(listOf(1), admitted)
        frames.offer(Token(2))
        assertEquals(STOPPED, cutoff.stop(key, CAMERA))
        pending.removeAt(0).invoke()
        frames.offer(Token(3))
        assertTrue(pending.isEmpty())
        assertEquals(listOf(1), borrowed)
        assertEquals(listOf(1), admitted)
        assertEquals(listOf(1, 2, 3), closed)
        checkPrivateContinuation()
    }

    @Test fun authorityGapDuringBorrowSuppressesOutputAndClosesAllTokensOnce() {
        start()
        duringBorrow = { assertEquals(DENIED, advance(3)) }
        frames.offer(Token(1))
        frames.offer(Token(2)) // Busy: no second pending frame.
        assertEquals(listOf(2), closed)
        pending.removeAt(0).invoke()
        frames.offer(Token(3))
        assertTrue(pending.isEmpty())
        assertEquals(listOf(1), borrowed)
        assertTrue(admitted.isEmpty())
        assertEquals(listOf(2, 1, 3), closed)
        assertEquals(listOf("video", "mic", "last"), cuts)
        checkPrivateContinuation()
    }

    private fun checkPrivateContinuation() {
        val out = ShortArray(960)
        assertNull(audio.poll(out)) // Even the pre-cutoff slot is gone.
        assertTrue(audio.offer(shortArrayOf(22), 1))
        assertNull(audio.poll(out))
        assertEquals(MicChunk(0, 1), audio.pollIso(out))
        assertEquals(11, out[0].toInt())
        assertEquals(MicChunk(1, 1), audio.pollIso(out))
        assertEquals(22, out[0].toInt())
        assertNull(audio.pollIso(out))
        assertTrue(audio.isoAllowed())
    }

    @Test fun staleStopsLeaveBothTracksThenExactMicStopPurgesOnlyTheLiveSlot() {
        start()
        for (wrong in listOf(key.copy(session = "other"), key.copy(revokeGeneration = "gen_2"),
            key.copy(destinationRevision = "rev_2"), key.copy(micResource = "other_mic"))) {
            for (track in SourceTrack.entries) assertEquals(DENIED, cutoff.stop(wrong, track))
            assertEquals(DENIED, cutoff.end(wrong))
        }
        assertTrue(cuts.isEmpty() && controls.videoRequested && controls.micRequested)
        assertTrue(audio.liveAllowed())
        repeat(2) { assertEquals(STOPPED, cutoff.stop(key, MIC)) }
        assertEquals(listOf("mic"), cuts)
        assertEquals(DENIED, scope.callback(key, MIC, yes))
        assertEquals(ACCEPTED, scope.callback(key, CAMERA, yes))
        checkPrivateContinuation()
        assertEquals(STOPPED, cutoff.stop(key, CAMERA))
        assertEquals(listOf("mic", "video", "last"), cuts)
    }

    @Test fun sessionEndAfterCameraStopRetiresMicWithoutStoppingPrivateAudio() {
        start()
        assertEquals(STOPPED, cutoff.stop(key, CAMERA))
        assertTrue(audio.liveAllowed())
        assertEquals(ACCEPTED, scope.callback(key, MIC, yes))
        assertEquals(STOPPED, cutoff.end(key))
        assertEquals(listOf("video", "mic", "last"), cuts)
        checkPrivateContinuation()
    }

    @Test fun uncertainAuthorityCutsBothEvenWhenAdvanceIsDenied() {
        start()
        assertEquals(DENIED, advance(3))
        for (track in SourceTrack.entries) assertEquals(DENIED, scope.callback(key, track, yes))
        assertEquals(listOf("video", "mic", "last"), cuts)
        checkPrivateContinuation()
    }

    @Test fun retiredHandlerCannotApplyValidReplacementCommandsToTheNewSession() {
        start()
        assertEquals(STOPPED, advance(2))
        val fresh = key.copy(session = "s2", revokeGeneration = "gen_2")
        assertEquals(ACCEPTED, scope.approveLocal(fresh, yes, yes))
        for (track in SourceTrack.entries) assertEquals(ACCEPTED, scope.startLocal(fresh, track, yes))
        for (track in SourceTrack.entries) assertEquals(DENIED, cutoff.stop(fresh, track))
        assertEquals(DENIED, cutoff.end(fresh))
        for (track in SourceTrack.entries) assertEquals(ACCEPTED, scope.callback(fresh, track, yes))
        val newCuts = mutableListOf<String>()
        val replacement = ComparisonCutoff(fresh, scope, BothControls(
            TakeStops({ error("unexpected ISO stop") }, { newCuts.add("last") }, { error("unexpected stop all") }),
            { newCuts.add("video") }, { newCuts.add("mic") }, shareMic = true,
        ))
        assertEquals(DENIED, replacement.end(key))
        assertTrue(newCuts.isEmpty())
        assertEquals(STOPPED, replacement.stop(fresh, CAMERA))
        assertEquals(ACCEPTED, scope.callback(fresh, MIC, yes))
        assertEquals(STOPPED, replacement.end(fresh))
        assertEquals(listOf("video", "mic", "last"), newCuts)
        assertEquals(listOf("video", "mic", "last"), cuts)
        checkPrivateContinuation()
    }

    @Test fun exactAdvanceClosesOldControlsAndCannotTransferQueuedAudio() {
        start()
        frames.offer(Token(1))
        assertEquals(STOPPED, advance(2))
        val fresh = key.copy(session = "s2", revokeGeneration = "gen_2")
        assertEquals(ACCEPTED, scope.approveLocal(fresh, yes, yes))
        assertEquals(DENIED, cutoff.end(key))
        assertEquals(DENIED, scope.callback(fresh, MIC, yes))
        assertEquals(ACCEPTED, scope.startLocal(fresh, CAMERA, yes))
        pending.removeAt(0).invoke()
        assertTrue(borrowed.isEmpty() && admitted.isEmpty())
        assertEquals(listOf(1), closed)
        assertEquals(ACCEPTED, scope.callback(fresh, CAMERA, yes))
        assertEquals(listOf("video", "mic", "last"), cuts)
        checkPrivateContinuation()
    }
}

// Test adapter for one submission. Intentionally has no Start or network entry point.
private class ComparisonCutoff(private val owner: SourceBinding, private val scope: SourceGeneration,
    private val controls: BothControls) {
    fun stop(key: SourceBinding, track: SourceTrack): SourceDecision {
        if (key != owner) return DENIED
        val result = scope.stop(key, track)
        if (result == STOPPED) {
            if (track == MIC) controls.stopMic() else controls.stopVideo()
        }
        return result
    }

    fun end(key: SourceBinding): SourceDecision {
        if (key != owner) return DENIED
        val result = scope.revokeSession(key)
        if (result == STOPPED) controls.stopSharing()
        return result
    }
}
