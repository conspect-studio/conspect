package studio.conspect.cast.tv.live.service

import org.junit.Assert.*
import org.junit.Test
import java.io.IOException
import java.nio.file.Files

/** Lead, design gate 2: "Stopped by you" was shown when the user had stopped nothing (the start never sent). */
class OutcomeNoteTest {
    private val t0 = 1_800_000_000_000L

    @Test fun aStartThatNeverSentSaysWhatFailedNeverStoppedByYou() {
        val r = OutcomeRecord(Outcome.STOPPED_BY_YOU, t0, t0 + 20_000, everSent = false, failure = "Camera in use by another app")
        assertEquals("Didn't go live · Camera in use by another app", OutcomeNote.text(r, t0 + 25_000))
        assertEquals("Didn't go live · nothing was sent", OutcomeNote.text(r.copy(failure = null), t0 + 25_000))
    }

    @Test fun aRealStopNamesTheBroadcastByHowLongItRan() {
        val r = OutcomeRecord(Outcome.STOPPED_BY_YOU, t0, t0 + 12 * 60_000, everSent = true)
        assertEquals("You stopped live after 12 min", OutcomeNote.text(r, t0 + 13 * 60_000))
        assertEquals("You stopped live after under a minute", OutcomeNote.text(r.copy(endedAtMs = t0 + 30_000), t0 + 40_000))
    }

    @Test fun theOwnStopFadesAfterTenMinutes() {
        val r = OutcomeRecord(Outcome.STOPPED_BY_YOU, t0, t0 + 60_000, everSent = true)
        assertNull(OutcomeNote.text(r, t0 + 60_000 + OutcomeNote.FRESH_MS + 1))
        assertNull("a clock that went back cannot date it", OutcomeNote.text(r, t0))
        assertNull(OutcomeNote.text(null, t0))
    }

    /** Lead: an ending the person did not choose stays until dismissed or the next Go live, even an hour later. */
    @Test fun anEndingTheyDidNotChooseStaysUntilDismissed() {
        val failed = OutcomeRecord(Outcome.STOPPED_BY_YOU, t0, t0 + 20_000, everSent = false, failure = "Camera permission off")
        assertEquals("Didn't go live · Camera permission off", OutcomeNote.text(failed, t0 + 3 * 3_600_000))
        val battery = OutcomeRecord(Outcome.ENDED_BATTERY, t0, t0 + 30 * 60_000, everSent = true)
        assertNotNull(OutcomeNote.text(battery, t0 + 5 * 3_600_000))
    }

    @Test fun isoFailureIsPersistedTruthfullyEvenWhenLiveHadSent() {
        val failed = OutcomeRecord(Outcome.ISO_FAILED, t0, t0 + 20_000, everSent = true,
            failure = "Camera unavailable")
        assertEquals("ISO recording failed · Camera unavailable", OutcomeNote.text(failed, t0 + 60_000))
    }

    @Test fun anInterruptedIsoOnlyTakeDoesNotClaimABroadcastEnded() {
        val stoppedIso = LiveIntent("eng", "src", true, true, true, false, t0, aliveAtMs = t0,
            sending = false, sent = true)
        val note = OutcomeNote.text(OutcomeRecord.afterDeath(Outcome.INTERRUPTED, stoppedIso, t0 + 30_000), t0 + 30_000)
        assertEquals("Recording interrupted just now · may be incomplete · not live now", note)
        val f = Files.createTempFile("outcome-iso", ".json").toFile()
        val store = OutcomeStore(f)
        val record = OutcomeRecord.afterDeath(Outcome.INTERRUPTED, stoppedIso, t0 + 30_000)
        store.record(record)
        assertEquals(record, store.peek())
    }

    @Test fun persistenceFailuresAreContainedAndHeartbeatsStillReschedule() {
        var calls = 0
        assertFalse(LiveService.persistLive("test") { throw IOException("disk full") })
        assertTrue(LiveService.heartbeatWrite({ throw IOException("disk full") }, { calls++ }))
        assertEquals(1, calls)
    }

    @Test fun theStoreTiesTheOutcomeToItsBroadcastAndDropsTheOldFormat() {
        val f = Files.createTempFile("outcome", ".json").toFile()
        val s = OutcomeStore(f)
        val r = OutcomeRecord(Outcome.ENDED_BATTERY, t0, t0 + 5, everSent = true)
        s.record(r)
        assertEquals(r, s.peek())
        assertEquals("kept until dismissed", r, s.peek())
        s.clear()
        assertNull(s.peek())
        f.writeText("STOPPED_BY_YOU") // written by the previous version: no broadcast to tie it to
        assertNull(s.peek())
        assertFalse(f.exists())
    }

    @Test fun sourceFailuresAreSaidPlainly() {
        assertEquals("Camera permission off", SourceFailure.camera(SecurityException("camera")))
        assertEquals("Camera in use by another app", SourceFailure.camera(IllegalStateException("camera error 1")))
        assertEquals("Camera in use by the ISO recording", SourceFailure.camera(IllegalStateException("camera busy")))
        assertEquals("Camera could not start", SourceFailure.camera(IOException("x")))
        assertEquals("Microphone permission off", SourceFailure.mic(SecurityException("mic")))
    }
}
