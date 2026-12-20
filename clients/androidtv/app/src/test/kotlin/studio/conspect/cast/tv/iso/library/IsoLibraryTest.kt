package studio.conspect.cast.tv.iso.library

import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.io.ByteArrayOutputStream

class IsoLibraryTest {
    @get:Rule val temp = TemporaryFolder()

    @Test fun incompleteTakesAreVisibleButNeverPlayableOrExportable() {
        val store = IsoClipStore(temp.root, reserveBytes = 0) { _, _ -> true }
        val ready = store.reserve(false, 1)
        ready.file.writeText("original")
        store.publish(ready.id)
        val interrupted = store.reserve(false, 1)
        store.publish(interrupted.id)
        val pending = store.reserve(false, 1)
        val rows = store.libraryRows()
        assertEquals(listOf(ready.id, interrupted.id), rows.map { it.id })
        assertNotNull(rows.first().clip)
        assertNull(rows.last().clip)
        assertTrue(pending.file.exists())
        assertFalse(store.delete(pending.id))
        val copy = ByteArrayOutputStream()
        assertThrows(java.io.IOException::class.java) { store.export(interrupted.id, copy) }
        assertEquals(0, copy.size())
        store.export(ready.id, copy)
        assertEquals("original", copy.toString())
        assertTrue(store.delete(interrupted.id))
        assertEquals(ready.id, store.libraryRows().single().id)
    }

    @Test fun strayIncompleteMarkerCannotBorrowAPublishedPreviewById() {
        val store = IsoClipStore(temp.root, reserveBytes = 0) { _, _ -> true }
        val ready = store.reserve(false, 1)
        ready.file.writeText("original")
        val published = checkNotNull(store.publish(ready.id))
        val marker = java.io.File(ready.file.parentFile, "incomplete.mp4")
        marker.writeText("damaged")
        val other = store.reserve(false, 1)
        store.publish(other.id)
        assertEquals(listOf(LibraryRow(ready.id, published), LibraryRow(other.id, null)), store.libraryRows())
        assertEquals("damaged", marker.readText())
        assertThrows(java.io.IOException::class.java) { store.delete(ready.id) }
    }

    @Test fun focusMovesToNextThenPreviousThenCamera() {
        val rows = listOf("a", "b", "c").map { LibraryRow(it, null) }
        assertEquals("b", rows.focusAfterDelete("a"))
        assertEquals("c", rows.focusAfterDelete("b"))
        assertEquals("b", rows.focusAfterDelete("c"))
        assertNull(rows.take(1).focusAfterDelete("a"))
    }

    @Test fun displayLabelsUseStableIdsAndTotalMinutes() {
        assertEquals("A1B2C3D4", LibraryRow("a1b2c3d4-more", null).shortId)
        assertEquals("04:18", duration(258_999_999))
        assertEquals("61:05", duration(3_665_000_000))
    }
}
