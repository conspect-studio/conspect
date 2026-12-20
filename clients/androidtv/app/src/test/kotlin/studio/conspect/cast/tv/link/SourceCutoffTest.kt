package studio.conspect.cast.tv.link

import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.iso.BothControls
import studio.conspect.cast.tv.iso.TakeStops
import studio.conspect.cast.tv.iso.camera.MicBuffer
import studio.conspect.cast.tv.iso.camera.MicChunk
import studio.conspect.cast.tv.link.SourceDecision.*
import studio.conspect.cast.tv.link.SourceTrack.*

/** Offline composition of Web #770/#773 comparisons with Android's local stop controls.
 * No grant verifier, sensor, transport, video frames or proof of receiver cutoff. */
class SourceCutoffTest {
    private val key = SourceBinding("s1", "proof_a", "tenant_a", "device_a", "instance_a", "object_a",
        "grant_a", "epoch_1", "dest_a", "rev_1", "gen_1", "publish", "camera_a", "mic_a")
    private val yes = TrackChoice(true, true)
    private val scope = SourceGeneration(key)
    private val audio = MicBuffer(withIso = true, elapsed = { 0L }) { null }
    private val cuts = mutableListOf<String>()
    private val controls = BothControls(
        TakeStops({ error("unexpected ISO stop") }, { cuts.add("last") }, { error("unexpected stop all") }),
        { cuts.add("video") }, { audio.stopLive(); cuts.add("mic") }, shareMic = true,
    )

    private fun start() {
        assertEquals(ACCEPTED, scope.approveLocal(key, yes, yes))
        for (track in SourceTrack.entries) assertEquals(ACCEPTED, scope.startLocal(key, track, yes))
        assertTrue(audio.start())
        assertTrue(audio.offer(shortArrayOf(11), 1))
    }

    private val cutoff = ComparisonCutoff(scope, controls)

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
        assertEquals(DENIED, cutoff.advance(3))
        for (track in SourceTrack.entries) assertEquals(DENIED, scope.callback(key, track, yes))
        assertEquals(listOf("video", "mic", "last"), cuts)
        checkPrivateContinuation()
    }

    @Test fun exactAdvanceClosesOldControlsAndCannotTransferQueuedAudio() {
        start()
        assertEquals(STOPPED, cutoff.advance(2))
        val fresh = key.copy(session = "s2", revokeGeneration = "gen_2")
        assertEquals(ACCEPTED, scope.approveLocal(fresh, yes, yes))
        assertEquals(DENIED, cutoff.end(key))
        assertEquals(DENIED, scope.callback(fresh, MIC, yes))
        assertEquals(listOf("video", "mic", "last"), cuts)
        checkPrivateContinuation()
    }
}

// Test adapter for one submission. Intentionally has no Start or network entry point.
private class ComparisonCutoff(private val scope: SourceGeneration, private val controls: BothControls) {
    fun stop(key: SourceBinding, track: SourceTrack) = scope.stop(key, track).also {
        if (it == STOPPED) {
            if (track == MIC) controls.stopMic() else controls.stopVideo()
        }
    }

    fun end(key: SourceBinding) = scope.revokeSession(key).also {
        if (it == STOPPED) controls.stopSharing()
    }

    // A feed gap is not a stale session command. Denial here retires both.
    fun advance(next: Long) = scope.advance(next, trusted = true).also { controls.stopSharing() }
}
