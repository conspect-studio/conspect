package studio.conspect.cast.tv.iso.library

import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import studio.conspect.cast.tv.iso.IsoClipInfo
import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.io.ByteArrayOutputStream
import java.io.IOException

class IsoLibraryRecoveryTest {
    @get:Rule val temp = TemporaryFolder()
    private val store by lazy { IsoClipStore(temp.root, reserveBytes = 0) { _, _ -> true } }
    private val info = IsoClipInfo(1280, 720, 2_100_000, false)

    private fun take(status: IsoClipStore.Status): IsoClipStore.Clip {
        val pending = store.reserve(false, 1)
        pending.file.writeText("sample")
        return store.publish(pending.id, status)!!
    }

    @Test fun failedStructuralCheckOverridesCompleteAndDoesNotDelete() {
        val clip = take(IsoClipStore.Status.COMPLETE)
        val page = store.page(clip.id) { null }
        assertNull(page.rows.single().clip)
        assertFalse(page.rows.single().canExportRaw)
        assertTrue(page.previews.isEmpty())
        assertEquals(clip, store.list().single())
    }

    @Test fun sharedFailureMarkerIsNotAnExportableSingleFile() {
        val take = store.reserveShared(1)
        take.video.writeText("camera bytes")
        take.audio.writeText("microphone bytes")
        store.abandonShared(take, discard = false)

        assertEquals(take.id, store.libraryRows().single().id)
        assertFalse(store.libraryRows().single().canExportRaw)
        assertEquals(0L, store.needsRepairBytes(take.id))
        assertThrows(IOException::class.java) {
            store.exportNeedsRepair(take.id) { throw AssertionError("opened destination for marker") }
        }
        assertEquals("camera bytes", take.video.readText())
        assertEquals("microphone bytes", take.audio.readText())
    }

    @Test fun nonemptyQuarantineOffersRawExportWithoutPlayback() {
        val quarantine = IsoClipStore(temp.root, reserveBytes = 0) { _, _ -> false }
        val take = quarantine.reserve(false, 1)
        take.file.writeText("repair input")
        assertNull(quarantine.publish(take.id))

        val row = quarantine.libraryRows().single()
        assertEquals(take.id, row.id)
        assertNull(row.clip)
        assertTrue(row.canExportRaw)
    }

    @Test fun unexpectedAudioIsNotPlayableOrExportableEvenIfOtherwiseValid() {
        val clip = take(IsoClipStore.Status.COMPLETE)
        val unexpected = info.copy(hasAudio = true)
        val page = store.page(clip.id) { unexpected }
        assertNull(page.rows.single().clip)
        assertTrue(page.previews.isEmpty())
        assertThrows(IllegalStateException::class.java) {
            store.exportVerified(clip, true, { _, _ -> unexpected }) { throw AssertionError("opened destination") }
        }
    }

    @Test fun exportRechecksIdentityStatusAndStructureBeforeOpeningDestination() {
        val clip = take(IsoClipStore.Status.RECOVERED)
        var opens = 0
        val out = ByteArrayOutputStream()
        val open = { opens++; out }
        for (stale in listOf(clip.copy(id = "different"), clip.copy(bytes = 1), clip.copy(modifiedAtMillis = 0),
            clip.copy(status = IsoClipStore.Status.COMPLETE))) {
            assertThrows(IllegalStateException::class.java) { store.exportVerified(stale, false, { _, _ -> info }, open) }
        }
        assertThrows(IllegalStateException::class.java) { store.exportVerified(clip, false, { _, _ -> null }, open) }
        assertEquals(0, opens)
        store.exportVerified(clip, false, { file, audio ->
            assertEquals(store.playbackFile(clip.id), file)
            assertFalse(audio)
            info
        }, open)
        assertEquals(1, opens)
        assertEquals("sample", out.toString())
        assertThrows(IOException::class.java) {
            store.exportVerified(clip, false, { _, _ -> info }) {
                object : ByteArrayOutputStream() { override fun close() { throw IOException("close failed") } }
            }
        }
        assertEquals(clip, store.list().single())
    }
}
