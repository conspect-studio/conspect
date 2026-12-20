package studio.conspect.cast.tv.iso.ui

import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.iso.BothControls
import studio.conspect.cast.tv.iso.IsoOutcome
import studio.conspect.cast.tv.iso.IsoState
import studio.conspect.cast.tv.iso.TakeStops
import studio.conspect.cast.tv.iso.ui.ActiveCapture.Stop

class ActiveCaptureTest {
    @Test fun ownerStopsRetireStalePanelActionsWithoutStoppingTheFile() {
        for (first in listOf(Stop.MIC, Stop.VIDEO)) {
            val take = TakeStops({ error("Stale save action") }, { events.add("last") }, { error("Stale stop all") })
            val controls = BothControls(take, { events.add("video") }, { events.add("mic") }, true)
            val panel = ActiveCapture(CaptureChoice.Selection(true, true, true, true), "Local", controls)
            val old = panel.update(recording, 10, 20)
            if (first == Stop.MIC) controls.stopMic() else controls.stopVideo()
            assertFalse(panel.press(old, Stop.ALL))
            val remaining = panel.update(recording, 10, 20)
            assertFalse(first in remaining.stops)
            assertEquals(if (first == Stop.MIC) null else 20, remaining.localPeak)
            assertEquals(if (first == Stop.MIC) "Local only · Camera only" else "Local only · Mic only", remaining.sources)
            controls.stopSharing()
            assertFalse(panel.press(remaining, Stop.RECORDING))
            val file = panel.update(recording, 10, 20)
            assertEquals(setOf(Stop.RECORDING), file.stops)
            assertEquals(10, file.recordPeak)
            assertNull(file.localPeak)
            assertEquals("Sharing stopped", file.sources)
        }
        assertEquals(listOf("mic", "video", "last", "video", "mic", "last"), events)
    }

    private val events = mutableListOf<String>()
    private var accepts = true
    private val recording = IsoState(busy = true, active = true, recording = true, startedAtMillis = 100)
    private fun panel(record: Boolean = true, share: Boolean = true): ActiveCapture {
        val take = TakeStops({ events.add("file"); accepts }, { events.add("last") }, { events.add("all") })
        val controls = BothControls(take, { events.add("camera") }, { events.add("mic") }, share)
        return ActiveCapture(CaptureChoice.Selection(true, share, true, record), "A / 52", controls)
    }

    @Test fun independentMicChoicesNeverImplyReceiverOrUnselectedMeter() {
        for (record in listOf(false, true)) for (share in listOf(false, true)) {
            val display = panel(record, share).update(recording, 12, 13)
            assertEquals("Recording", display.file)
            assertEquals("A / 52", display.destination)
            assertEquals(if (share) "Local only · Camera + mic" else "Local only · Camera only", display.sources)
            assertEquals(if (record) 12 else null, display.recordPeak)
            assertEquals(if (share) 13 else null, display.localPeak)
            assertEquals(share, Stop.MIC in display.stops)
        }
    }

    @Test fun eachTrackStopRequiresFreshIntentAndNeverRestarts() {
        for (first in listOf(Stop.MIC, Stop.VIDEO)) {
            val active = panel()
            val old = active.update(recording, 0, 0)
            assertTrue(active.press(old, first))
            assertFalse(active.press(old, Stop.ALL))
            val one = active.update(recording, 5, 6)
            assertFalse(first in one.stops)
            assertEquals("Local only · " + if (first == Stop.VIDEO) "Mic only" else "Camera only", one.sources)
            assertEquals(if (first == Stop.VIDEO) 6 else null, one.localPeak)
            assertTrue(active.press(one, Stop.SHARING))
            val none = active.update(recording, 7, 8)
            assertEquals("Sharing stopped", none.sources)
            assertEquals(setOf(Stop.RECORDING), none.stops)
            assertEquals(7, none.recordPeak)
            assertNull(none.localPeak)
            assertTrue(active.press(none, Stop.RECORDING))
            assertFalse(active.press(none, Stop.RECORDING))
        }
        assertEquals(listOf("mic", "camera", "last", "file", "camera", "mic", "last", "file"), events)
    }

    @Test fun refusalLeavesControlsAndAcceptedStopWaitsForValidatedFile() {
        val active = panel()
        accepts = false
        val initial = active.update(recording, 0, 0)
        assertFalse(active.press(initial, Stop.RECORDING))
        accepts = true
        assertTrue(active.press(active.update(recording, 0, 0), Stop.RECORDING))
        val closing = active.update(recording, 5, 9)
        assertEquals("Saving private file…", closing.file)
        assertNull(closing.recordPeak)
        assertFalse(Stop.RECORDING in closing.stops)
        val saved = recording.copy(recording = false, outcome = IsoOutcome.SAVED)
        assertNotEquals("Saved locally", active.update(saved).file)
        val finished = active.update(saved.copy(clipId = "clip"), 5, 9)
        assertEquals("Saved locally", finished.file)
        assertEquals(9, finished.localPeak)
        assertTrue(active.press(finished, Stop.ALL))
        assertEquals(listOf("file", "file", "camera", "mic", "last", "all"), events)
    }

    @Test fun meterTicksPreserveButtonsButStopOrTakeReplacementInvalidatesThem() {
        val active = panel()
        val first = active.update(recording, 0, 0)
        active.update(recording, 123, 456)
        assertFalse(panel().press(first, Stop.ALL))
        assertTrue(active.press(first, Stop.ALL))
        assertTrue(active.update(recording).stops.isEmpty())
        assertFalse(active.press(first, Stop.ALL))
    }

    @Test fun failureLeavesSecondaryStopsUntilTerminalThenRejectsNewSession() {
        val active = panel()
        val before = active.update(recording)
        val failed = active.update(recording.copy(recording = false, outcome = IsoOutcome.FAILED))
        assertEquals("Recording failed", failed.file)
        assertFalse(active.press(before, Stop.RECORDING))
        assertTrue(Stop.ALL in failed.stops)
        assertTrue(active.update(IsoState(outcome = IsoOutcome.FAILED)).stops.isEmpty())
        assertFalse(active.press(failed, Stop.ALL))
        assertTrue(active.update(recording).stops.isEmpty())
        assertTrue(events.isEmpty())
    }
}
