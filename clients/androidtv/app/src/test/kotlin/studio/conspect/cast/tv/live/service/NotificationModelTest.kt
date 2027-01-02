package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class NotificationModelTest {
    private val base = OffScreenFacts(Sending.SENDING, camera = true, micOn = true, micWanted = true, muted = false,
        inCall = false, iso = true, notSendingS = 0, qualityLowered = false)

    @Test fun missingRecordingTakesPriorityOverLowerQuality() {
        val reduced = base.copy(qualityLowered = true)
        assertEquals(Text.LIVE_TEXT_QUALITY_LOWERED, NotificationModel.ongoingText(reduced).second)
        val failed = reduced.copy(isoUnavailable = true)
        assertEquals(Text.LIVE_TEXT_ISO_UNAVAILABLE, NotificationModel.ongoingText(failed).second)
        assertEquals(Text.LIVE_TEXT_ISO_NO_PICTURE, NotificationModel.ongoingText(failed.copy(isoNoPicture = true)).second)
    }

    @Test fun aWantedButUnavailableTakeDoesNotAdvertiseRecording() {
        val waiting = base.copy(isoUnavailable = true)
        assertEquals(Text.LIVE_TEXT_ISO_UNAVAILABLE, NotificationModel.ongoingText(waiting).second)
        val alone = waiting.copy(sending = Sending.NOTHING_LIVE)
        assertEquals(Text.LIVE_TITLE_ISO_UNAVAILABLE to Text.LIVE_TEXT_ISO_UNAVAILABLE, NotificationModel.ongoingText(alone))
        assertTrue(NotificationModel.applies(OffScreenEvent.ISO_STALLED, alone))
    }

    /** A camera that gives no pictures is not a disk: no alert or status may send the user to check storage. */
    @Test fun aCameraStallHasItsOwnWordsWhetherOrNotLive() {
        for (sending in Sending.entries) {
            val f = base.copy(sending = sending, isoUnavailable = true, isoNoPicture = true)
            assertTrue(NotificationModel.applies(OffScreenEvent.ISO_NO_PICTURE, f))
            val line = NotificationModel.alert(OffScreenEvent.ISO_NO_PICTURE, f)
            assertEquals(Text.LIVE_ALERT_ISO_NO_PICTURE to Text.LIVE_ALERT_ISO_NO_PICTURE_TEXT, line.titleText to line.bodyText)
            assertEquals(Priority.HIGH to Cue.SOUND_AND_HAPTIC, line.priority to line.cue)
        }
        val noPicture = base.copy(isoUnavailable = true, isoNoPicture = true)
        assertEquals(Text.LIVE_TEXT_ISO_NO_PICTURE, NotificationModel.ongoingText(noPicture).second)
        assertEquals(Text.LIVE_TITLE_ISO_UNAVAILABLE to Text.LIVE_TEXT_ISO_NO_PICTURE,
            NotificationModel.ongoingText(noPicture.copy(sending = Sending.NOTHING_LIVE)))
        assertFalse(NotificationModel.applies(OffScreenEvent.ISO_NO_PICTURE, noPicture.copy(sending = Sending.NOTHING_LIVE, iso = false)))
    }

    @Test fun neverSaysSendingWhenNothingIsSent() {
        for (s in listOf(Sending.NOT_SENDING, Sending.NOTHING_LIVE)) for (call in listOf(true, false)) {
            val (title, _) = NotificationModel.ongoing(base.copy(sending = s, inCall = call))
            assertFalse(title, title.contains("sending") && !title.contains("not_sending"))
        }
        assertEquals("live_title_sending_camera_mic", NotificationModel.ongoing(base).first)
        assertEquals("live_title_sending_camera", NotificationModel.ongoing(base.copy(micOn = false, inCall = true)).first)
        assertEquals("live_text_not_sending_for", NotificationModel.ongoing(base.copy(sending = Sending.NOT_SENDING, notSendingS = 240)).second)
    }

    @Test fun silentMicIsNotAConnectionFailureOrAnActiveMic() {
        val silent = base.copy(camera = false, micOn = false, muted = true, iso = false)
        assertEquals(Text.LIVE_TITLE_MIC_SILENT to Text.LIVE_TEXT_MIC_SILENT, NotificationModel.ongoingText(silent))
        assertEquals(Text.LIVE_TEXT_MIC_SILENT, NotificationModel.alert(OffScreenEvent.RESTORED, silent).bodyText)
        assertEquals(Text.LIVE_TITLE_NOT_SENDING, NotificationModel.ongoingText(silent.copy(sending = Sending.NOT_SENDING)).first)
    }

    @Test fun everyTransitionHasAnAlertAndTheStrongOnesAreHigh() {
        for (e in OffScreenEvent.entries) assertTrue(e.name, NotificationModel.alert(e, base).title.isNotEmpty())
        for (e in listOf(OffScreenEvent.RESTORED, OffScreenEvent.NOT_SENDING, OffScreenEvent.OPERATOR_ENDED, OffScreenEvent.TAKEN_OVER)) {
            val l = NotificationModel.alert(e, base)
            assertEquals(e.name, Priority.HIGH, l.priority); assertEquals(e.name, Cue.SOUND_AND_HAPTIC, l.cue)
        }
        assertEquals(Cue.HAPTIC, NotificationModel.alert(OffScreenEvent.LEFT_WHILE_LIVE, base).cue)
        assertEquals("live_alert_picture_still_sent", NotificationModel.alert(OffScreenEvent.MIC_TAKEN, base).text)
    }

    @Test fun recordingOnlyPostsOnlyRecordingAlertsAndNeverSpeaksOfLive() {
        val iso = base.copy(sending = Sending.NOTHING_LIVE)
        val kept = setOf(OffScreenEvent.ISO_STALLED, OffScreenEvent.ISO_NO_PICTURE, OffScreenEvent.STORAGE_FULL, OffScreenEvent.BATTERY_LOW,
            OffScreenEvent.MIC_TAKEN, OffScreenEvent.MIC_BACK)
        assertEquals(kept, OffScreenEvent.entries.filter { NotificationModel.applies(it, iso) }.toSet())
        val noMic = OffScreenEvent.entries.filter { NotificationModel.applies(it, iso.copy(micWanted = false)) }
        assertEquals(kept - OffScreenEvent.MIC_TAKEN - OffScreenEvent.MIC_BACK, noMic.toSet())
        assertEquals(Text.LIVE_ALERT_BATTERY_LOW_RECORDING, NotificationModel.alert(OffScreenEvent.BATTERY_LOW, iso).titleText)
        assertEquals(Text.LIVE_ALERT_ISO_STALLED_RECORDING, NotificationModel.alert(OffScreenEvent.ISO_STALLED, iso).titleText)
        assertEquals(Text.LIVE_ALERT_STORAGE_FULL_RECORDING_TEXT, NotificationModel.alert(OffScreenEvent.STORAGE_FULL, iso).bodyText)
        assertEquals(Text.LIVE_ALERT_MIC_TAKEN_RECORDING_TEXT, NotificationModel.alert(OffScreenEvent.MIC_TAKEN, iso).bodyText)
        assertEquals(Text.LIVE_ALERT_CALL_ENDED_RECORDING_TEXT, NotificationModel.alert(OffScreenEvent.MIC_BACK, iso).bodyText)
        for (muted in listOf(true, false)) for (call in listOf(true, false)) for (low in listOf(true, false)) {
            val text = NotificationModel.ongoingText(iso.copy(muted = muted, inCall = call, qualityLowered = low)).second
            assertEquals(if (call) Text.LIVE_TEXT_RECORDING_MIC_IN_CALL else Text.LIVE_TEXT_RECORDING_ONLY, text)
        }
    }

    @Test fun whileLiveEveryAlertStillPostsWithLiveWords() {
        for (s in listOf(Sending.SENDING, Sending.NOT_SENDING))
            for (e in OffScreenEvent.entries) assertTrue(e.name, NotificationModel.applies(e, base.copy(sending = s)))
        assertEquals(Text.LIVE_ALERT_BATTERY_LOW, NotificationModel.alert(OffScreenEvent.BATTERY_LOW, base).titleText)
        assertEquals(Text.LIVE_ALERT_ISO_STALLED, NotificationModel.alert(OffScreenEvent.ISO_STALLED, base).titleText)
        assertEquals(Text.LIVE_ALERT_STORAGE_FULL, NotificationModel.alert(OffScreenEvent.STORAGE_FULL, base).titleText)
    }

    @Test fun lockScreenVersionNamesNoEngine() {
        // Only the listed keys format the engine name; the public version never uses them with a name.
        val all = OffScreenEvent.entries.flatMap { listOf(NotificationModel.alert(it, base).title, NotificationModel.alert(it, base).text) }
        assertTrue(NotificationModel.NAMES_ENGINE.all { it in all || it.startsWith("live_title_sending") })
    }
}
