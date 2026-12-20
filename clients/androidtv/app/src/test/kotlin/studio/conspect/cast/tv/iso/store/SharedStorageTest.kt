package studio.conspect.cast.tv.iso.store

import java.io.File
import java.io.IOException
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class SharedStorageTest {
    @get:Rule val temp = TemporaryFolder()
    private var free = 500L
    private fun open() = IsoClipStore(temp.root, 100L, { free }) { file, mic -> mic && file.readText() == "joined" }
    private val store by lazy { open() }
    private fun take() = store.reserveShared(200).also {
        it.video.writeText("video")
        it.audio.writeText("audio")
    }

    @Test fun capacityAllowsBothInputsAndOutputWithoutWrapping() {
        free = 499
        assertThrows(IOException::class.java) { store.reserveShared(200) }
        free = Long.MAX_VALUE
        assertThrows(IOException::class.java) { store.reserveShared(Long.MAX_VALUE) }
        free = 500
        val t = take()
        free = 119
        assertFalse(store.hasMuxRoom(t, 10))
        assertThrows(IOException::class.java) { store.joinShared(t, 10) { _, _, _ -> fail() } }
        free = 120
        assertTrue(store.hasMuxRoom(t, 10))
        assertFalse(store.hasMuxRoom(t, Long.MAX_VALUE))
    }

    @Test fun interruptedMuxNeverPublishesInputsOrUnverifiedOutput() {
        val t = take()
        assertFalse(store.delete(t.id))
        assertThrows(IOException::class.java) {
            store.joinShared(t, 1) { _, _, out -> out.writeText("joined"); throw IOException() }
        }
        val reopened = open()
        assertTrue(reopened.recover().isEmpty())
        assertEquals(listOf(t.id), reopened.incompleteIds())
        assertEquals("video", t.video.readText())
        assertEquals("audio", t.audio.readText())
        assertThrows(IOException::class.java) { reopened.playbackFile(t.id) }
        assertTrue(reopened.delete(t.id))
        assertFalse(t.video.parentFile!!.exists())
    }

    @Test fun handoffSurvivesProcessRestartAndReclaimsOnlyKnownInputs() {
        val t = take()
        val other = File(t.audio.parentFile, "keep.m4a").apply { writeText("keep") }
        store.joinShared(t, 1) { video, audio, out ->
            assertEquals(t.video, video)
            assertEquals(t.audio, audio)
            out.writeText("joined")
        }
        assertTrue(t.video.exists() && t.audio.exists())
        assertTrue(store.list().isEmpty())
        val reopened = open()
        val clip = reopened.recover().single()
        assertEquals(true, clip.microphone)
        assertEquals(IsoClipStore.Status.RECOVERED, clip.status)
        assertEquals("joined", reopened.playbackFile(t.id).readText())
        assertFalse(t.video.exists() || t.audio.exists())
        assertTrue(reopened.recover().isEmpty())
        assertTrue(reopened.delete(t.id))
        assertEquals("keep", other.readText())
    }

    @Test fun invalidJoinRetainsSourcesUntilExplicitDelete() {
        val t = take()
        store.joinShared(t, 1) { _, _, out -> out.writeText("invalid") }
        assertNull(store.publish(t.id))
        assertTrue(t.audio.exists() && t.video.exists())
        assertTrue(store.delete(t.id))
        assertFalse(t.audio.parentFile!!.exists())
    }

    @Test fun restartAfterCommitFinishesCleanupWithoutRepublishing() {
        val t = take()
        store.joinShared(t, 1) { _, _, out -> out.writeText("joined") }
        val dir = t.video.parentFile!!
        assertTrue(File(dir, "pending-mic.mp4").renameTo(File(dir, "mic-complete.mp4")))
        val reopened = open()
        assertTrue(reopened.recover().isEmpty())
        assertFalse(t.video.exists() || t.audio.exists())
        assertEquals(IsoClipStore.Status.COMPLETE, reopened.list().single().status)
        assertEquals("joined", reopened.playbackFile(t.id).readText())
    }

    @Test fun failedMediaSyncPreservesMuxAndBothInputsUntilRecovery() {
        val t = take()
        store.joinShared(t, 1) { _, _, out -> out.writeText("joined") }
        val pending = File(t.video.parentFile, "pending-mic.mp4")
        var attempts = 0
        val blocked = IsoClipStore(temp.root, syncMedia = { file ->
            assertEquals(pending, file)
            assertTrue(t.video.exists() && t.audio.exists())
            attempts++
            throw IOException("injected media sync failure")
        }) { _, _ -> true }
        assertThrows(IOException::class.java) { blocked.publish(t.id) }
        assertTrue(blocked.recover().isEmpty())
        assertEquals(2, attempts)
        assertTrue(blocked.list().isEmpty() && blocked.incompleteIds().isEmpty())
        assertThrows(IOException::class.java) { blocked.playbackFile(t.id) }
        assertEquals("joined", pending.readText())
        assertEquals("video", t.video.readText())
        assertEquals("audio", t.audio.readText())
        val clip = open().recover().single()
        assertEquals(IsoClipStore.Status.RECOVERED, clip.status)
        assertEquals(true, clip.microphone)
        assertFalse(t.video.exists() || t.audio.exists())
    }

    @Test fun failedReadLeavesStagedInputsForRetry() {
        val t = take()
        store.joinShared(t, 1) { _, _, out -> out.writeText("joined") }
        val unavailable = IsoClipStore(temp.root) { _, _ -> throw IOException() }
        assertTrue(unavailable.recover().isEmpty())
        assertTrue(t.video.exists() && t.audio.exists())
        assertEquals(t.id, open().recover().single().id)
    }

    @Test fun cannotSubstituteAnotherReservationOrOverwriteHandoff() {
        val t = take()
        val other = take()
        assertThrows(IllegalArgumentException::class.java) {
            store.joinShared(t.copy(audio = other.audio), 1) { _, _, _ -> fail() }
        }
        store.joinShared(t, 1) { _, _, out -> out.writeText("joined") }
        assertThrows(IOException::class.java) { store.joinShared(t, 1) { _, _, _ -> fail() } }
        assertEquals(IsoClipStore.Status.COMPLETE, store.publish(t.id)!!.status)
        assertFalse(t.audio.exists() || t.video.exists())
        assertTrue(other.audio.exists())
    }
}
