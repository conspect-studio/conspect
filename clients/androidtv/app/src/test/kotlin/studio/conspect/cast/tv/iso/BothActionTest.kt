package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.iso.camera.LiveOptIn

class BothActionTest {
    @Test fun cameraRetirementBeforeStopRecordingDoesNotStrandTheFile() {
        for (shareMic in listOf(false, true)) {
            val video = LiveOptIn().apply { claim(); activate() }
            val cuts = mutableListOf<String>()
            val stops = TakeStops({ cuts.lastOrNull() == "last" }, { cuts.add("last") }, { error("Stop all") })
            val controls = BothControls(stops, { video.stop(); cuts.add("video") },
                { cuts.add("mic") }, shareMic) { video.revoked }
            controls.stopMic()
            assertFalse(controls.stopRecording()) // failed handoff while video survives
            assertTrue(video.acceptingFrames)
            video.retire() // unexpected Camera2 sequence end, no Stop video tap
            assertTrue(controls.stopRecording())
            assertFalse(controls.videoRequested)
            controls.stopSharing()
            assertEquals(if (shareMic) listOf("mic", "video", "last") else listOf("video", "last"), cuts)
        }
    }

    @Test fun onlyIrrevocableVideoLossCountsAndItNeverCutsTheRemainingMic() {
        val video = LiveOptIn().apply { claim() }
        val cuts = mutableListOf<String>()
        val stops = TakeStops({ false }, { cuts.add("last") }, { error("Stop all") })
        val controls = BothControls(stops, { video.stop(); cuts.add("video") },
            { cuts.add("mic") }, true) { video.revoked }
        assertFalse(controls.stopRecording()) // not yet accepting is not revoked
        assertTrue(controls.videoRequested && cuts.isEmpty())
        video.activate()
        video.stop() // lost surface buffer
        assertFalse(controls.stopRecording())
        assertTrue(controls.micRequested)
        assertEquals(listOf("video"), cuts)
        controls.stopMic()
        assertEquals(listOf("video", "mic", "last"), cuts)
    }

    @Test fun nestedSourceStopsNotifyOnceAfterBothCallbacksReturn() {
        for (videoFirst in listOf(true, false)) {
            val calls = mutableListOf<String>()
            val take = TakeStops({ false }, { calls.add("last") }, { error("Keep recording") })
            lateinit var controls: BothControls
            controls = BothControls(take, {
                if (videoFirst) controls.stopMic()
                calls.add("video")
            }, {
                if (!videoFirst) controls.stopVideo()
                calls.add("mic")
            }, true)
            if (videoFirst) controls.stopVideo() else controls.stopMic()
            controls.stopSharing()
            val expected = if (videoFirst) listOf("mic", "video") else listOf("video", "mic")
            assertEquals(expected + "last", calls)
        }
    }

    @Test fun stopAllStillCutsOffSiblingAndTakeWhenOneCallbackThrows() {
        for (failVideo in listOf(true, false)) {
            val calls = mutableListOf<String>()
            val take = TakeStops({ false }, { calls.add("unconfirmed") }, { calls.add("all") })
            val controls = BothControls(take, {
                calls.add("video")
                if (failVideo) error("video")
            }, {
                calls.add("mic")
                if (!failVideo) error("mic")
            }, true)
            assertThrows(IllegalStateException::class.java) { controls.stopAll() }
            assertEquals(listOf("video", "mic", "all"), calls)
        }
    }

    @Test fun revokeOnlySelectedTracksOnceAndNotifyAfterLastLocalCutoff() {
        for (share in listOf(true, false)) for (micFirst in listOf(true, false)) {
            val calls = mutableListOf<String>()
            val take = TakeStops({ false }, { calls.add("last") }, { calls.add("all") })
            val buttons = BothControls(take, { calls.add("video") }, { calls.add("mic") }, share)
            assertFalse(buttons.stopRecording())
            assertTrue(calls.isEmpty())
            if (micFirst) buttons.stopMic() else buttons.stopVideo()
            if (share) assertEquals(listOf(if (micFirst) "mic" else "video"), calls)
            buttons.stopSharing(); buttons.stopSharing(); buttons.stopAll()
            val order = if (!share) listOf("video") else if (micFirst) listOf("mic", "video") else listOf("video", "mic")
            assertEquals(order + listOf("last", "all"), calls)
        }
    }

    @Test fun everyChoiceDispatchesExactlyOneWriterWithIndependentLiveConsent() {
        for (record in listOf(false, true)) for (live in listOf(false, true)) {
            val action = BothAction(record, live)
            val calls = mutableListOf<Pair<Boolean, Boolean>>()
            fun tap() = action.consume(busy = false, foreground = true, cameraAllowed = true,
                micAllowed = record || live, videoRevoked = false,
                silent = { calls.add(false to it) }, audio = { calls.add(true to it) })
            assertTrue(tap())
            assertFalse(tap())
            assertEquals(listOf(record to live), calls)
        }
    }

    @Test fun denialConsumesActionWithoutFallbackOrRetryOnRestoration() {
        for (record in listOf(false, true)) for (live in listOf(false, true)) {
            for (fault in 0..4) {
                if (fault == 3 && !record && !live) continue
                val action = BothAction(record, live)
                fun tap(failure: Int) = action.consume(failure == 0, failure != 1, failure != 2,
                    failure != 3, failure == 4, { fail("silent fallback") }, { fail("audio fallback") })
                assertFalse(tap(fault))
                assertFalse(tap(-1))
            }
        }
    }

    @Test fun reentrantOrThrowingDispatchStillConsumesTheAction() {
        val action = BothAction(false, true)
        fun tap(open: (Boolean) -> Unit) = action.consume(false, true, true, true, false, open, { fail() })
        assertThrows(IllegalStateException::class.java) {
            tap {
                assertFalse(tap { fail() })
                error("surface refused")
            }
        }
        assertFalse(tap { fail() })
    }
}
