package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.IsoResult
import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.util.ArrayDeque

class SilentBothTest {
    @get:Rule val folder = TemporaryFolder()
    private val jobs = ArrayDeque<Runnable>()
    private val timers = ArrayDeque<Runnable>()
    private var free = 200L * 1024 * 1024
    private var camera = true
    private var cameraClosed = false
    private var micAllowed = true
    private var visible = true
    private val store by lazy { IsoClipStore(folder.root, usableBytes = { free }) { _, mic -> !mic } }
    private val controller by lazy {
        IsoController({ store }, { free }, { mic -> camera && !mic }, { 40L },
            { jobs.add(it) }, { error("unexpected export") }, { jobs.add(it) }, { timers.add(it) }, audioCovered = { error("unexpected AAC") },
            micOnlyPermitted = { micAllowed }) {
            _, _, _ -> error("never fall back to ISO alone")
        }
    }
    private var opens = 0
    private val stops = mutableListOf<IsoReason>()
    private lateinit var output: java.io.File
    private lateinit var closed: (IsoResult) -> Unit
    private lateinit var detached: (BothResult) -> Unit
    private fun drain() { while (jobs.isNotEmpty()) jobs.remove().run() }
    private fun start() = controller.startSilentBoth("0", { visible }) { options, started, finished ->
        opens++
        check(!options.microphone && options.isForeground())
        output = options.output
        output.writeText("video")
        closed = finished
        started()
        object : IsoStop {
            override fun cameraClosedCleanly() = cameraClosed
            override fun request(reason: IsoReason) { stops.add(reason) }
            override fun stopIsoKeepingLive(saved: (BothResult) -> Unit): Boolean {
                detached = saved
                return true
            }
        }
    }
    private fun result() = IsoResult(output, IsoReason.STOPPED, true, true)
    private fun save() = detached(BothResult(result(), true) { _, _, _ -> error("no mux") })

    @Test fun fileCallbackAndUncertainCameraCloseCannotReleaseCameraRequirement() {
        for ((reason, released) in listOf(IsoReason.STOPPED to true, IsoReason.STOPPED to false, IsoReason.ERROR to true)) {
            val route = SilentRoute({}, {})
            route.micStarted()
            route.handoff {}
            val file = folder.newFile()
            route.fileClosed(IsoResult(file, IsoReason.STOPPED, true, true))
            assertFalse(route.cameraClosedCleanly())
            route.cameraClosed(IsoResult(file, reason, true, released))
            assertEquals(reason == IsoReason.STOPPED && released, route.cameraClosedCleanly())
        }
    }

    @Test fun silentRecordingLeavesOnlyLiveMicGrantAfterCameraClosure() {
        start(); drain(); assertTrue(controller.stopIsoKeepingLive())
        cameraClosed = true; camera = false; save(); drain()
        controller.permissionsChanged(); assertTrue(stops.isEmpty())
        micAllowed = false; controller.permissionsChanged()
        assertEquals(listOf(IsoReason.PERMISSION_LOST), stops)
        closed(result()); drain(); assertFalse(controller.busy)
        assertEquals(false, store.list().single().microphone)
    }

    @Test fun noMicPermissionOrAudioWriterAndOnePublication() {
        start(); drain()
        assertTrue(controller.state.recording)
        assertFalse(controller.state.microphone)
        controller.permissionsChanged()
        assertTrue(stops.isEmpty())
        assertTrue(controller.stopIsoKeepingLive())
        save(); drain()
        val clip = store.list().single()
        assertEquals(false, clip.microphone)
        assertEquals(IsoClipStore.Status.COMPLETE, clip.status)
        assertTrue(controller.busy && controller.state.active && !controller.state.microphone)
        start(); drain(); assertEquals(1, opens)
        camera = false
        controller.permissionsChanged()
        assertEquals(listOf(IsoReason.PERMISSION_LOST), stops)
        closed(result()); drain()
        assertFalse(controller.busy)
        assertEquals(clip.id, controller.state.clipId)
        assertEquals(listOf(clip), store.list())
    }

    @Test fun cancelAfterDetachDoesNotDiscardPendingSave() {
        start(); drain(); assertTrue(controller.stopIsoKeepingLive())
        controller.cancel(); save(); closed(result()); drain()
        assertEquals(IsoOutcome.SAVED, controller.state.outcome)
        assertFalse(controller.busy)
        assertEquals(1, store.list().size)
    }

    @Test fun lowSpacePreservesSecondaryVideoWithoutDoubleBudget() {
        start(); drain()
        free = IsoCapacity.STOP_AT + 1
        timers.remove().run(); drain(); assertTrue(controller.state.recording)
        free--
        timers.remove().run(); drain(); assertFalse(controller.state.recording)
        save(); drain()
        assertEquals(IsoClipStore.Status.LOW_SPACE, store.list().single().status)
        assertTrue(stops.isEmpty())
        controller.stop(); closed(result()); drain(); assertFalse(controller.busy)
    }

    @Test fun noLateOpenAndCancelBeforeHandoffDiscards() {
        start(); visible = false; drain(); assertEquals(0, opens)
        visible = true; start(); drain(); controller.cancel(); closed(result()); drain()
        assertEquals(1, opens)
        assertEquals(IsoOutcome.CANCELLED, controller.state.outcome)
        assertTrue(store.list().isEmpty())
    }
}
