package studio.conspect.cast.tv.live.session

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead (#1070): each named ingest refusal gets its own remedy; nothing goes sound only without saying so. */
class RefusalTest {
    private val top = VideoStep(1280, 720, 30)
    private fun sup(programmeFps: Int? = null, audio: Boolean = true) =
        LiveSupervisor(LiveSupervisor.ladder(top), wantAudio = audio, programmeFps = programmeFps)
    private fun refuse(s: LiveSupervisor, r: IngestRefusal?, now: Long = 0) =
        s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.Codec("refused", r), HoldKind.ENCODING, now))

    @Test fun theStatusNameReachesTheFailure() {
        val s = IngestStatus.parse("""{"state":"ended","receiving":{"video":false,"audio":false},"end_reason":"refused",
            "refusal":"resolution_too_high"}""")
        assertEquals(IngestRefusal.RESOLUTION_TOO_HIGH, (s.endFailure() as LegFailure.Codec).refusal)
        assertEquals(IngestRefusal.UNKNOWN, IngestRefusal.of("something_new"))
        assertNull(IngestRefusal.of(null))
        assertEquals(HoldKind.ENCODING, s.endFailure()!!.hold)
    }

    @Test fun resolutionTooHighStepsToTheNextSmallerSizeAtTheFullRate() {
        val s = sup()
        assertEquals(listOf(SupEffect.Reconfigure(Encoding(VideoStep(854, 480, 30), true))), refuse(s, IngestRefusal.RESOLUTION_TOO_HIGH))
        assertEquals(Encoding(VideoStep(320, 180, 30), true), refuse(s, IngestRefusal.RESOLUTION_TOO_HIGH).let { s.encoding })
        // At the smallest size: sound only, and the screen is told why.
        refuse(s, IngestRefusal.RESOLUTION_TOO_HIGH)
        assertNull(s.encoding.video)
        assertTrue(Notice.Refused(RefusedPart.PICTURE, IngestRefusal.RESOLUTION_TOO_HIGH) in s.notices)
        assertEquals("Studio refused the picture · sound only · trying again · picture too large for this studio",
            RefusalWords.line(Notice.Refused(RefusedPart.PICTURE, IngestRefusal.RESOLUTION_TOO_HIGH)))
    }

    @Test fun frameRateTooHighStepsToTheHighestRateNotBelowTheProgramme() {
        val s = LiveSupervisor(LiveSupervisor.ladder(VideoStep(1280, 720, 60)), wantAudio = true, programmeFps = 30)
        refuse(s, IngestRefusal.FRAME_RATE_TOO_HIGH)
        assertEquals(VideoStep(1280, 720, 50), s.encoding.video)   // the highest standard rate under 60, not below 30
        refuse(s, IngestRefusal.FRAME_RATE_TOO_HIGH)
        assertEquals(VideoStep(1280, 720, 30), s.encoding.video)
        // Never below the programme: the picture is refused instead, said.
        refuse(s, IngestRefusal.FRAME_RATE_TOO_HIGH)
        assertNull(s.encoding.video)
        assertTrue(Notice.Refused(RefusedPart.PICTURE, IngestRefusal.FRAME_RATE_TOO_HIGH) in s.notices)
        // Unknown programme rate: no slower rate is ever chosen.
        val u = sup(programmeFps = null); refuse(u, IngestRefusal.FRAME_RATE_TOO_HIGH)
        assertNull(u.encoding.video)
    }

    @Test fun aFormatRefusalNeverStepsDownTriesTheOtherFormatOnceThenFindsThePart() {
        val s = sup()
        s.on(SupEvent.LegLive(LegId.PUBLISH, 0))
        assertEquals(listOf(SupEffect.Reconfigure(Encoding(top, true, VideoFormat.AVC1))), refuse(s, IngestRefusal.UNSUPPORTED_CODEC))
        // Still refused: picture alone (same size, same format).
        s.on(SupEvent.LegLive(LegId.PUBLISH, 0))
        refuse(s, IngestRefusal.UNSUPPORTED_CODEC)
        assertEquals(Encoding(top, false, VideoFormat.AVC1), s.encoding)
        // Still refused: sound alone. Accepted: so the picture is what is refused.
        s.on(SupEvent.LegLive(LegId.PUBLISH, 0))
        refuse(s, IngestRefusal.UNSUPPORTED_CODEC)
        assertEquals(Encoding(null, true, VideoFormat.AVC1), s.encoding)
        s.on(SupEvent.LegLive(LegId.PUBLISH, 1_000))
        s.on(SupEvent.PublishAccepted(1_000))
        assertTrue(Notice.Refused(RefusedPart.PICTURE, IngestRefusal.UNSUPPORTED_CODEC) in s.notices)
        // The picture is tried again later at the SAME size (never a step down for a format refusal).
        val fx = s.on(SupEvent.Tick(1_000 + 120_000))
        assertEquals(listOf(SupEffect.Reconfigure(Encoding(top, true, VideoFormat.AVC1))), fx)
    }

    @Test fun aSoundRefusalNeverStopsThePicture() {
        val s = sup()
        refuse(s, IngestRefusal.BAD_CATALOG)                 // other format
        refuse(s, IngestRefusal.BAD_CATALOG)                 // picture alone...
        s.on(SupEvent.PublishAccepted(500))           // ...accepted: the sound was refused
        assertEquals(Encoding(top, false, VideoFormat.AVC1), s.encoding)
        assertTrue(Notice.Refused(RefusedPart.SOUND, IngestRefusal.BAD_CATALOG) in s.notices)
        assertFalse(s.notices.any { it is Notice.AudioOnly })
        // The sound is tried again by itself; refused again, picture only again (the picture is never dropped).
        assertEquals(listOf(SupEffect.Reconfigure(Encoding(top, true, VideoFormat.AVC1))), s.on(SupEvent.Tick(500 + 120_000)))
        refuse(s, IngestRefusal.BAD_CATALOG, 130_000)
        assertEquals(Encoding(top, false, VideoFormat.AVC1), s.encoding)
    }

    @Test fun consumedVideoRetryWhilePublishHeldIsRearmedOnLive() {
        val s = sup()
        repeat(3) { refuse(s, IngestRefusal.UNSUPPORTED_CODEC) }
        s.on(SupEvent.PublishAccepted(1_000)) // audio-only; picture retry at 121_000
        s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.Network("offline"), HoldKind.SESSION, 2_000))
        assertEquals(emptyList<SupEffect>(), s.on(SupEvent.Tick(121_000))) // publish held: deadline consumed
        s.on(SupEvent.LegLive(LegId.PUBLISH, 200_000))
        assertEquals(listOf(SupEffect.ScheduleTick(200_000)), s.on(SupEvent.PublishAccepted(200_000)))
        assertEquals(listOf(SupEffect.Reconfigure(Encoding(top, true, VideoFormat.AVC1))), s.on(SupEvent.Tick(200_000)))
        assertEquals(emptyList<SupEffect>(), s.on(SupEvent.Tick(200_000))) // no duplicate or immediate loop
    }

    @Test fun personHoldClearsStaleRetrySoDecisionDoesNotResumeByOldTick() {
        val s = sup()
        // Publish owns a retry deadline; a later person hold supersedes it.
        s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.Network("offline"), HoldKind.ENCODING, 0))
        // Establish a real retryAt[ PUBLISH ] via the session retry route.
        s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.fromHttp(401), HoldKind.SESSION, 10))
        s.on(SupEvent.Renewed(RenewOutcome.REFRESH_REFUSED, 0))
        s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.PersonNeeded(PersonReason.TAKEN_OVER), HoldKind.PERSON, 1))
        assertEquals(emptyList<SupEffect>(), s.on(SupEvent.Tick(120_000)))
        assertEquals(listOf(SupEffect.Resume(LegId.PUBLISH)), s.on(SupEvent.PersonDecided(LegId.PUBLISH, 120_001)))
    }

    @Test fun signInCancelsPendingOldSessionRetryBeforeOpeningReplacement() {
        val s = sup()
        s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.SessionEnded, HoldKind.SESSION, 0))
        s.on(SupEvent.Renewed(RenewOutcome.REFRESH_REFUSED, 0))
        assertEquals(listOf(SupEffect.RenewSession), s.on(SupEvent.SignedIn(59_999)))
        assertTrue(s.on(SupEvent.Tick(60_000)).isEmpty())
        assertEquals(listOf(SupEffect.Resume(LegId.PUBLISH)), s.on(SupEvent.Renewed(RenewOutcome.OK, 60_010)))
    }

    @Test fun backendRetryDoesNotResumeTheOldCredentialAlongsideRenewal() {
        val s = sup()
        assertEquals(listOf(SupEffect.RenewSession),
            s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.SessionEnded, HoldKind.SESSION, 0)))
        assertEquals(listOf(SupEffect.ScheduleTick(2_010)), s.on(SupEvent.Renewed(RenewOutcome.BACKEND_UNREACHABLE, 10)))
        assertEquals(listOf(SupEffect.Resume(LegId.PUBLISH)), s.on(SupEvent.Tick(2_010)))
        assertTrue(s.on(SupEvent.SignedIn(2_011)).isEmpty())
        assertEquals(listOf(SupEffect.RenewSession),
            s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.SessionEnded, HoldKind.SESSION, 2_015)))
        assertEquals(listOf(SupEffect.Resume(LegId.PUBLISH)), s.on(SupEvent.Renewed(RenewOutcome.OK, 2_020)))
    }

    @Test fun freshSessionsThatCannotAcquireALeaseBackOffUntilPublishRecovers() {
        val s = sup()
        fun denied(at: Long) = s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.fromHttp(401), HoldKind.SESSION, at))
        assertEquals(listOf(SupEffect.RenewSession), denied(0))
        assertEquals(listOf(SupEffect.Resume(LegId.PUBLISH)), s.on(SupEvent.Renewed(RenewOutcome.OK, 10)))
        assertEquals(listOf(SupEffect.ScheduleTick(2_010)), denied(11))
        assertEquals(emptyList<SupEffect>(), s.on(SupEvent.Tick(2_009)))
        assertEquals(listOf(SupEffect.RenewSession), s.on(SupEvent.Tick(2_010)))
        s.on(SupEvent.Renewed(RenewOutcome.OK, 2_020))
        assertEquals(listOf(SupEffect.ScheduleTick(7_020)), denied(2_021))
        s.on(SupEvent.LegLive(LegId.PUBLISH, 2_030))
        s.on(SupEvent.PublishAccepted(2_030))
        assertEquals(listOf(SupEffect.RenewSession), denied(2_031))
    }

    @Test fun renewalPersonDecisionClearsRefreshRetryDeadline() {
        val s = sup()
        s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.fromHttp(401), HoldKind.SESSION, 0))
        assertEquals(listOf(SupEffect.ScheduleTick(60_000)), s.on(SupEvent.Renewed(RenewOutcome.REFRESH_REFUSED, 0)))
        assertEquals(listOf(SupEffect.RenewSession), s.on(SupEvent.SignedIn(1)))
        assertEquals(emptyList<SupEffect>(), s.on(SupEvent.Renewed(RenewOutcome.OK, 2, PersonReason.TAKEN_OVER)))
        assertEquals(emptyList<SupEffect>(), s.on(SupEvent.Tick(60_000))) // the old retry must not resume it
        assertTrue(Notice.Person(LegId.PUBLISH, PersonReason.TAKEN_OVER) in s.notices)
        assertEquals(listOf(SupEffect.Resume(LegId.PUBLISH)), s.on(SupEvent.PersonDecided(LegId.PUBLISH, 60_001)))
    }

    @Test fun consumedSoundRetryWhilePublishHeldIsRearmedOnLive() {
        val s = sup()
        refuse(s, IngestRefusal.BAD_CATALOG)
        refuse(s, IngestRefusal.BAD_CATALOG)
        s.on(SupEvent.PublishAccepted(500)) // picture only; sound retry at 120_500
        s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.Network("offline"), HoldKind.SESSION, 1_000))
        assertEquals(emptyList<SupEffect>(), s.on(SupEvent.Tick(120_500)))
        s.on(SupEvent.LegLive(LegId.PUBLISH, 200_000))
        assertEquals(listOf(SupEffect.ScheduleTick(200_000)), s.on(SupEvent.PublishAccepted(200_000)))
        assertEquals(listOf(SupEffect.Reconfigure(Encoding(top, true, VideoFormat.AVC1))), s.on(SupEvent.Tick(200_000)))
        assertEquals(emptyList<SupEffect>(), s.on(SupEvent.Tick(200_000)))
    }

    @Test fun nothingAcceptedRetriesTheSameQualityWithBackoff() {
        val s = sup()
        repeat(3) { refuse(s, IngestRefusal.UNKNOWN) }       // format, picture alone, sound alone
        val fx = refuse(s, IngestRefusal.UNKNOWN, 10_000)    // everything refused
        assertEquals(listOf(SupEffect.ScheduleTick(15_000)), fx)
        assertEquals(listOf(SupEffect.Reconfigure(Encoding(top, true, VideoFormat.AVC1))), s.on(SupEvent.Tick(15_000)))
        assertEquals(top, s.encoding.video)                  // never smaller
    }

    @Test fun anUnnamedRefusalStillUsesTheLadderAndSaysSo() {
        val s = sup()
        repeat(3) { refuse(s, null) }
        refuse(s, null)
        assertNull(s.encoding.video)
        assertTrue(Notice.Refused(RefusedPart.PICTURE, null) in s.notices)
        assertEquals("Studio refused the picture · sound only · trying again · not accepted",
            RefusalWords.line(Notice.Refused(RefusedPart.PICTURE, null)))
    }
}
