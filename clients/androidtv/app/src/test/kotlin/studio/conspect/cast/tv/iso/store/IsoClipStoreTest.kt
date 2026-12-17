package studio.conspect.cast.tv.iso.store

import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.nio.file.Files
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class IsoClipStoreTest {
    @get:Rule val temp = TemporaryFolder()

    private fun store() = IsoClipStore(temp.root) { file, mic ->
        file.readText() == if (mic) "audio" else "silent"
    }

    @Test fun preflightLeavesHeadroomAndRejectsOverflow() {
        val library = IsoClipStore(temp.root, reserveBytes = 50, usableBytes = { 100 }) { _, _ -> true }
        assertThrows(IOException::class.java) { library.reserve(false, 51) }
        assertThrows(IOException::class.java) { library.reserve(false, Long.MAX_VALUE) }
        assertThrows(IllegalArgumentException::class.java) { library.reserve(false, 0) }
        assertTrue(library.reserve(false, 50).file.isFile)
    }

    @Test fun privateUntilPublishedThenExportsExactBytesAndDeletes() {
        val library = store()
        val take = library.reserve(false, 10)
        assertTrue(take.file.toPath().startsWith(temp.root.toPath()))
        assertEquals("mp4", take.file.extension)
        take.file.writeText("silent")
        assertTrue(library.list().isEmpty())
        assertFalse(library.delete(take.id))
        assertThrows(IOException::class.java) { library.export(take.id, ByteArrayOutputStream()) }
        val clip = requireNotNull(library.publish(take.id))
        assertFalse(take.file.exists())
        assertEquals(6L, clip.bytes)
        assertEquals(clip, store().list().single())
        assertEquals("silent", library.playbackFile(clip.id).readText())
        val out = ByteArrayOutputStream()
        assertEquals(6L, library.export(clip.id, out))
        assertEquals("silent", out.toString())
        assertTrue(library.delete(clip.id))
        assertFalse(library.delete(clip.id))
        assertTrue(store().list().isEmpty())
    }

    @Test fun restartUsesOriginalMicChoicesAndIsIdempotent() {
        val old = store()
        val audio = old.reserve(true, 10)
        val silent = old.reserve(false, 10)
        val mismatch = old.reserve(false, 10)
        val empty = old.reserve(true, 10)
        audio.file.writeText("audio")
        silent.file.writeText("silent")
        mismatch.file.writeText("audio")
        val library = store()
        assertEquals(setOf(audio.id, silent.id), library.recover().map { it.id }.toSet())
        assertTrue(store().recover().isEmpty())
        assertTrue(store().list().all { it.status == IsoClipStore.Status.RECOVERED })
        assertEquals(setOf(empty.id, mismatch.id), library.incompleteIds().toSet())
        assertThrows(IOException::class.java) { library.playbackFile(mismatch.id) }
        assertTrue(library.delete(mismatch.id))
        assertEquals(listOf(empty.id), library.incompleteIds())
    }

    @Test fun interruptedTakesRetainStatusAndMediaAcrossRestarts() {
        val old = store()
        for (status in IsoClipStore.Status.values()) {
            val take = old.reserve(false, 10)
            take.file.writeText("silent")
            val clip = requireNotNull(old.publish(take.id, status))
            val reopened = store()
            assertTrue(reopened.recover().isEmpty())
            assertEquals(status, reopened.list().single().status)
            assertEquals(clip, reopened.list().single())
            val out = ByteArrayOutputStream()
            reopened.export(clip.id, out)
            assertEquals("silent", out.toString())
            assertTrue(reopened.delete(clip.id))
            assertTrue(store().list().isEmpty())
        }
    }

    @Test fun publicationRetainsOriginalAudioChoiceButLegacyFilesDoNotInventOne() {
        val old = store()
        for (mic in listOf(false, true)) {
            val pending = old.reserve(mic, 1)
            pending.file.writeText(if (mic) "audio" else "silent")
            val recovered = store().recover().single()
            assertEquals(mic, recovered.microphone)
            assertEquals(mic, store().list().single().microphone)
            val published = old.playbackFile(recovered.id)
            assertTrue(published.renameTo(File(published.parentFile, "clip.mp4")))
            val legacy = store().list().single()
            assertNull(legacy.microphone)
            assertEquals(IsoClipStore.Status.UNKNOWN, legacy.status)
            assertTrue(old.delete(legacy.id))
        }
    }

    @Test fun invalidCloseIsQuarantinedAndNeverRevalidated() {
        val library = store()
        val take = library.reserve(true, 10)
        take.file.writeText("silent")
        assertNull(library.publish(take.id))
        assertEquals(listOf(take.id), library.incompleteIds())
        assertTrue(IsoClipStore(temp.root) { _, _ -> true }.recover().isEmpty())
        assertTrue(library.list().isEmpty())
    }

    @Test fun staleOutputCannotReplaceAnEarlierTake() {
        val library = store()
        val take = library.reserve(false, 10)
        take.file.writeText("silent")
        assertNotNull(library.publish(take.id))
        take.file.writeText("replacement")
        assertTrue(IsoClipStore(temp.root) { _, _ -> true }.recover().isEmpty())
        assertEquals("silent", library.playbackFile(take.id).readText())
    }

    @Test fun rejectsPathsAndDoesNotFollowLinks() {
        val library = store()
        val take = library.reserve(false, 10)
        val outside = temp.newFile("other")
        outside.writeText("silent")
        assertTrue(take.file.delete())
        Files.createSymbolicLink(take.file.toPath(), outside.toPath())
        assertTrue(library.recover().isEmpty())
        assertTrue(library.list().isEmpty())
        for (id in listOf("../other", "", outside.path, "${take.id}/..")) {
            assertThrows(IllegalArgumentException::class.java) { library.delete(id) }
            assertThrows(IllegalArgumentException::class.java) { library.playbackFile(id) }
        }
        assertEquals("silent", outside.readText())
    }
}
