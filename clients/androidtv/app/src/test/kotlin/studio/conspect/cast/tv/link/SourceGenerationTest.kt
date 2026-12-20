package studio.conspect.cast.tv.link

import org.junit.Assert.assertEquals
import org.junit.Test
import studio.conspect.cast.tv.link.SourceDecision.*
import studio.conspect.cast.tv.link.SourceTrack.*

// Offline comparison only: Web #773 3830f475e573f5677109f4145fc6fee99b1800b6
// docs/contracts/app-install/generation-fence-evidence/check.test.mjs (SHA256
// fd0f7cbc75ed0902b15d47dd8274fe38002c3923634840f855bf24e0019ca08c).
class SourceGenerationTest {
    private val first = SourceBinding("s1", "proof_a", "tenant_a", "device_a", "instance_a", "object_a",
        "grant_a", "epoch_1", "dest_a", "rev_1", "gen_1", "publish", "camera_a", "mic_a")
    private val next = first.copy(session = "s2", revokeGeneration = "gen_2")
    private val yes = TrackChoice(true, true)
    private val no = TrackChoice(true, false)
    private fun SourceGeneration.review(key: SourceBinding) = approveLocal(key, yes, yes)

    @Test fun sessionAndGenerationAreSeparateChecks() = with(SourceGeneration(first)) {
        assertEquals(ACCEPTED, review(first))
        assertEquals(STOPPED, advance(2, trusted = true))
        assertEquals(ACCEPTED, review(next))
        assertEquals(DENIED, startLocal(next.copy(revokeGeneration = "gen_1"), CAMERA, yes))
        assertEquals(DENIED, startLocal(next.copy(session = "s1"), CAMERA, yes))
        assertEquals(ACCEPTED, startLocal(next, CAMERA, yes))
    }

    @Test fun invalidIdentifiersAndOutOfOrderAuthority() {
        for (id in listOf("", "UPPER", "has space", "a".repeat(49))) {
            assertEquals(DENIED, SourceGeneration(first).review(first.copy(session = id)))
        }
        for (g in listOf(1L, 0L)) with(SourceGeneration(first)) {
            assertEquals(DENIED, advance(g, trusted = true))
            assertEquals(DENIED, review(first))
        }
    }

    @Test fun staleEventsCannotAffectReplacement() = with(SourceGeneration(first)) {
        assertEquals(ACCEPTED, review(first))
        for (track in SourceTrack.entries) assertEquals(ACCEPTED, startLocal(first, track, yes))
        assertEquals(STOPPED, advance(2, trusted = true))
        assertEquals(DENIED, callback(first, CAMERA, yes))
        assertEquals(ACCEPTED, review(next))
        for (track in SourceTrack.entries) assertEquals(ACCEPTED, startLocal(next, track, yes))
        assertEquals(DENIED, stop(first, CAMERA))
        assertEquals(DENIED, revokeSession(first))
        for (track in SourceTrack.entries) assertEquals(ACCEPTED, callback(next, track, yes))
    }

    @Test fun trackVsSessionRevocation() = with(SourceGeneration(first)) {
        assertEquals(ACCEPTED, review(first))
        for (track in SourceTrack.entries) assertEquals(ACCEPTED, startLocal(first, track, yes))
        assertEquals(STOPPED, stop(first, CAMERA))
        assertEquals(DENIED, callback(first, CAMERA, yes))
        assertEquals(ACCEPTED, callback(first, MIC, yes))
        assertEquals(STOPPED, revokeSession(first))
        assertEquals(DENIED, callback(first, MIC, yes))
    }

    @Test fun unresolvedOrInvalidAuthorityPermanentlyClosesThisModel() {
        for (g in listOf(2L, 3L, null)) with(SourceGeneration(first)) {
            assertEquals(ACCEPTED, review(first))
            assertEquals(ACCEPTED, startLocal(first, CAMERA, yes))
            if (g == null) assertEquals(STOPPED, unresolved())
            else assertEquals(DENIED, advance(g, trusted = g != 2L))
            assertEquals(DENIED, callback(first, CAMERA, yes))
            assertEquals(DENIED, review(next))
            assertEquals(DENIED, advance(2, trusted = true))
            assertEquals(DENIED, review(first.copy(session = "fresh")))
        }
    }

    @Test fun freshGenerationCannotReplayConsentOrSubstituteAnotherLineage() = with(SourceGeneration(first)) {
        assertEquals(ACCEPTED, review(first))
        assertEquals(ACCEPTED, startLocal(first, CAMERA, yes))
        assertEquals(STOPPED, advance(2, trusted = true))
        assertEquals(DENIED, review(next.copy(session = first.session)))
        assertEquals(DENIED, review(next.copy(micResource = "other")))
        assertEquals(DENIED, review(next.copy(destinationRevision = "rev_2")))
        assertEquals(DENIED, startLocal(next, MIC, yes))
        assertEquals(ACCEPTED, approveLocal(next, no, yes))
        assertEquals(DENIED, startLocal(next, CAMERA, yes))
        assertEquals(ACCEPTED, startLocal(next, MIC, yes))
        assertEquals(DENIED, stop(next.copy(revokeGeneration = "gen_1"), MIC))
        assertEquals(DENIED, revokeSession(next.copy(session = first.session)))
        assertEquals(ACCEPTED, callback(next, MIC, yes))
        assertEquals(DENIED, advance(2, trusted = true))
        assertEquals(DENIED, callback(next, MIC, yes))
    }
}
