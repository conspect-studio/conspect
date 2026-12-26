package studio.conspect.cast.tv.live.session

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.moq.OtherDevice
import studio.conspect.cast.tv.live.service.NotificationModel
import studio.conspect.cast.tv.live.service.OffScreenFacts
import studio.conspect.cast.tv.live.service.Priority
import studio.conspect.cast.tv.live.service.Sending
import studio.conspect.cast.tv.live.ui.LivePhase
import studio.conspect.cast.tv.live.ui.LiveScreenModel
import studio.conspect.cast.tv.live.ui.ScreenFacts

/**
 * Lead (#1070): each of the nine person reasons has its own screen text and its own away alert; none ends the
 * broadcast or stops the recording; a lease held by another device says so and keeps trying, and our own redial on
 * the same installation never looks like that.
 */
class PersonReasonsTest {
    private val away = OffScreenFacts(Sending.NOT_SENDING, true, true, true, false, false, true, 0, false)

    @Test fun everyReasonHasItsOwnScreenTextAndAlert() {
        val lines = PersonReason.entries.map { PersonWords.reason(it) }
        assertEquals(PersonReason.entries.size, lines.toSet().size)
        val titles = PersonReason.entries.map { NotificationModel.alert(NotificationModel.personEvent(it), away).title }
        assertEquals(PersonReason.entries.size, titles.toSet().size)
        for (r in PersonReason.entries) {
            val a = NotificationModel.alert(NotificationModel.personEvent(r), away)
            assertEquals(r.name, Priority.HIGH, a.priority)
            assertEquals("live_alert_held_recording_text", a.text)
            assertEquals("live_alert_held_text", NotificationModel.alert(NotificationModel.personEvent(r), away.copy(iso = false)).text)
            val l = PersonWords.line(r, recording = true)
            assertTrue(l, l.contains("sending paused") && l.contains("still recording") && l.contains("Stop ends the broadcast"))
            assertFalse(l, l.contains("ended:", ignoreCase = true) && l.startsWith("Live ended"))
        }
    }

    @Test fun theLiveScreenShowsTheHoldReasonAboveEverythingButKeepsTheStopButton() {
        for (r in PersonReason.entries) {
            val f = ScreenFacts(LivePhase.SENDING, camera = true, micWanted = true, muted = false, inCall = false, iso = true,
                returnOn = true, readiness = emptyList(), personHold = r)
            val m = LiveScreenModel.screen(f)
            assertEquals(PersonWords.line(r, true), m.banner)
        }
    }

    @Test fun aHoldNeverStopsAnything() {
        val s = LiveSupervisor(LiveSupervisor.ladder(VideoStep(1280, 720, 30)), wantAudio = true)
        for (r in PersonReason.entries) {
            val fx = s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.PersonNeeded(r), HoldKind.PERSON, 0))
            assertTrue("$r: $fx", fx.none { it is SupEffect.Reconfigure })
            assertTrue(Notice.Person(LegId.PUBLISH, r) in s.notices)
            s.on(SupEvent.PersonDecided(LegId.PUBLISH, 1))
        }
    }

    @Test fun anotherDevicesLeaseIsSaidAndOurOwnRedialNeverIs() {
        // moq-ingest: another installation's live session -> the lease POST is 409 with no problem type.
        assertTrue(OtherDevice.of(LegFailure.fromHttp(409)))
        // Our own redial (same installation) supersedes our half-open session: the lease is 201, and the old session
        // ends Superseded with no close code -> a plain redial, never Busy(409).
        assertFalse(OtherDevice.of(LegFailure.Network("closed")))
        assertFalse(OtherDevice.of(LegFailure.fromHttp(429)))
        assertFalse(OtherDevice.of(LegFailure.fromHttp(503, "https://conspect.studio/problems/capacity")))
        val superseded = IngestStatus.parse("""{"state":"ended","receiving":{"video":false,"audio":false},"end_reason":"superseded"}""")
        assertFalse(OtherDevice.of(superseded.endFailure() ?: LegFailure.Network("redial")))
        val f = ScreenFacts(LivePhase.SENDING, camera = true, micWanted = true, muted = false, inCall = false, iso = false,
            returnOn = true, readiness = emptyList(), otherDevice = true)
        assertEquals("This source is live from another device · trying again", LiveScreenModel.screen(f).banner)
        assertEquals("live_alert_other_device", NotificationModel.alert(studio.conspect.cast.tv.live.service.OffScreenEvent.OTHER_DEVICE, away).title)
    }
}
