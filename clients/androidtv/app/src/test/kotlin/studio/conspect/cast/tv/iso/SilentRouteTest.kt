package studio.conspect.cast.tv.iso

import java.io.File
import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.IsoResult

class SilentRouteTest {
    private val events = mutableListOf<String>()
    private val result = IsoResult(File("silent"), IsoReason.STOPPED, true)
    private val route = SilentRoute({ events.add("stopMic") }, { events.add("closed") })

    @Test fun terminalMicLossRetiresItsControlAndDoesNotStrandRecordingStop() {
        for (videoFirst in listOf(false, true)) {
            events.clear()
            var sharingStopped = false
            val take = TakeStops({ sharingStopped }, { sharingStopped = true; events.add("last") }, { fail() })
            val controls = BothControls(take, { events.add("video") }, { events.add("mic") }, true)
            val silent = SilentRoute({}, { events.add("closed") }, controls::stopMic)
            silent.micStarted()
            if (videoFirst) controls.stopVideo()
            silent.micClosed()
            silent.micClosed()
            assertFalse(controls.micRequested)
            assertEquals(!videoFirst, controls.videoRequested)
            assertEquals(videoFirst, sharingStopped)
            controls.stopVideo()
            assertTrue(controls.stopRecording())
            assertEquals(if (videoFirst) listOf("video", "mic", "last") else listOf("mic", "video", "last"), events)
            silent.cameraClosed(result)
            assertEquals("closed", events.last())
        }
    }

    @Test fun noAudioConsentHasNoMicrophoneDependency() {
        route.cameraClosed(result)
        assertEquals(listOf("closed"), events)
    }

    @Test fun independentMicLossDoesNotStopSilentCameraOrReopen() {
        route.micStarted()
        route.micClosed()
        assertTrue(events.isEmpty())
        route.cameraClosed(result)
        assertEquals(listOf("closed"), events)
    }

    @Test fun wholeStopWaitsForActualMicClosure() {
        route.micStarted()
        route.cameraClosed(result)
        assertEquals(listOf("stopMic"), events)
        route.micClosed()
        assertEquals(listOf("stopMic", "closed"), events)
    }

    @Test fun micSurvivesVideoLossAfterSaveUntilExplicitStop() {
        route.micStarted()
        route.handoff { events.add("saved") }
        route.fileClosed(result)
        route.cameraClosed(result)
        assertEquals(listOf("saved"), events)
        route.stop()
        route.micClosed()
        assertEquals(listOf("saved", "stopMic", "closed"), events)
    }

    @Test fun micOnlyHandoffSavesAtCameraClosureOnce() {
        route.micStarted()
        route.handoff { events.add("saved") }
        route.cameraClosed(result)
        assertEquals(listOf("saved"), events)
        route.micClosed()
        assertEquals(listOf("saved", "closed"), events)
    }

    @Test fun cameraFailureNeverStrandsTheMicrophone() {
        route.micStarted()
        route.handoff { events.add("reported") }
        route.cameraClosed(IsoResult(File("silent"), IsoReason.ERROR, false))
        assertEquals(listOf("reported", "stopMic"), events)
        route.micClosed()
        assertEquals("closed", events.last())
    }
}
