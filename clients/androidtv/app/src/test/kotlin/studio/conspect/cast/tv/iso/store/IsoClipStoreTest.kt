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
        // The store returns canonical paths; the JVM temp root can have a symlinked ancestor.
        assertTrue(take.file.toPath().startsWith(temp.root.canonicalFile.toPath()))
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

    @Test fun oneTransientStorageFailureDoesNotHideEarlierOrOtherRecoverableTakes() {
        val old = store()
        val earlier = old.reserve(false, 1)
        earlier.file.writeText("silent")
        assertNotNull(old.publish(earlier.id))
        val blocked = old.reserve(true, 1)
        blocked.file.writeText("audio")
        val other = old.reserve(false, 1)
        other.file.writeText("silent")
        val recovering = IsoClipStore(temp.root) { file, mic ->
            if (file == blocked.file) throw IOException("transient read failure")
            !mic && file.readText() == "silent"
        }
        assertEquals(other.id, recovering.recover().single().id)
        assertEquals(setOf(earlier.id, other.id), recovering.list().map { it.id }.toSet())
        assertTrue(recovering.incompleteIds().isEmpty())
        assertEquals("audio", blocked.file.readText())
        assertThrows(IOException::class.java) { recovering.publish(blocked.id) }
        val retried = store().recover().single()
        assertEquals(blocked.id, retried.id)
        assertEquals(true, retried.microphone)
        assertEquals(IsoClipStore.Status.RECOVERED, retried.status)
    }

    @Test fun oneFailedSyncDoesNotBlockOtherTakesOrPromoteInvalidMedia() {
        val library = store()
        val stalled = library.reserve(false, 1).also { it.file.writeText("silent") }
        val good = library.reserve(true, 1).also { it.file.writeText("audio") }
        val bad = library.reserve(true, 1).also { it.file.writeText("bad") }
        val synced = mutableSetOf<java.io.File>()
        val recovering = IsoClipStore(temp.root, syncMedia = { file ->
            synced.add(file)
            if (file == stalled.file) throw IOException("delayed write failure")
        }) { file, mic -> file.readText() == if (mic) "audio" else "silent" }
        assertEquals(good.id, recovering.recover().single().id)
        assertEquals(setOf(stalled.file, good.file), synced)
        assertEquals(listOf(bad.id), recovering.incompleteIds())
        assertEquals("silent", stalled.file.readText())
        assertEquals(stalled.id, store().recover().single().id)
    }

    @Test fun aFailedRepairKeepsThePendingTakeForTheNextRecovery() {
        val take = store().reserve(true, 10)
        take.file.writeText("audio")
        var validations = 0
        val failing = IsoClipStore(temp.root, repairMedia = { throw IOException("transient repair failure") }) { _, _ ->
            validations++
            true
        }
        assertThrows(IOException::class.java) { failing.publish(take.id, IsoClipStore.Status.INTERRUPTED) }
        assertTrue(failing.recover().isEmpty())
        assertEquals(0, validations)
        assertEquals("audio", take.file.readText())
        assertTrue(failing.list().isEmpty())
        assertTrue(failing.incompleteIds().isEmpty())
        val retried = store().recover().single()
        assertEquals(take.id, retried.id)
        assertEquals(true, retried.microphone)
        assertEquals(IsoClipStore.Status.RECOVERED, retried.status)
        assertEquals("audio", store().playbackFile(take.id).readText())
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

    @Test fun deletingAnIncompleteEntryCannotRemoveAPublishedClipWithTheSameId() {
        val library = store()
        val take = library.reserve(false, 10)
        take.file.writeText("silent")
        assertNotNull(library.publish(take.id))
        val incomplete = File(take.file.parentFile, "incomplete.mp4")
        incomplete.writeText("damaged")
        assertTrue(take.id in library.incompleteIds())
        assertThrows(IOException::class.java) { library.delete(take.id) }
        assertEquals("damaged", incomplete.readText())
        assertEquals("silent", store().playbackFile(take.id).readText())
        assertTrue(incomplete.delete())
        assertTrue(library.delete(take.id))
    }

    @Test fun deletionCannotResurrectAConflictingPendingTakeOnRestart() {
        for (published in listOf(true, false)) for (staleMic in listOf(true, false)) {
            val library = store()
            val take = library.reserve(false, 10)
            take.file.writeText(if (published) "silent" else "invalid")
            assertEquals(published, library.publish(take.id) != null)
            val stale = File(take.file.parentFile, if (staleMic) "pending-mic.mp4" else "pending-silent.mp4")
            stale.writeText(if (staleMic) "audio" else "silent")
            assertThrows(IOException::class.java) { library.delete(take.id) }
            assertTrue(stale.isFile)
            assertTrue(store().recover().isEmpty())
            if (published) assertEquals("silent", store().playbackFile(take.id).readText())
            else assertTrue(take.id in store().incompleteIds())
            assertTrue(stale.delete())
            assertTrue(library.delete(take.id))
        }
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

    /** #1070 (lead): a live take killed mid-write is cut to its last whole fragment and published as recovered. */
    @Test fun aTornFragmentedTakeIsCutBackAndPublishedAsRecovered() {
        fun box(type: String, payload: Int) = java.nio.ByteBuffer.allocate(8 + payload).apply { putInt(8 + payload); put(type.toByteArray()) }.array()
        val whole = box("ftyp", 8) + box("moov", 8 + 8).also { m ->
            // moov { mvex {} }: the fragmented-movie marker the scan looks for.
            java.nio.ByteBuffer.wrap(m, 8, 8).apply { putInt(8); put("mvex".toByteArray()) }
        } + box("moof", 16) + box("mdat", 100) + box("moof", 16) + box("mdat", 100)
        val torn = whole + box("moof", 16) + box("mdat", 4000).copyOf(300)
        var validated: Long = -1
        val library = IsoClipStore(temp.root) { file, _ -> validated = file.length(); true }
        val take = library.reserve(true, 10)
        take.file.writeBytes(torn)
        val recovered = IsoClipStore(temp.root) { file, _ -> validated = file.length(); true }.recover().single()
        assertEquals(IsoClipStore.Status.RECOVERED, recovered.status)
        assertEquals(whole.size.toLong(), validated)
        assertEquals(whole.size.toLong(), recovered.bytes)
    }
}
