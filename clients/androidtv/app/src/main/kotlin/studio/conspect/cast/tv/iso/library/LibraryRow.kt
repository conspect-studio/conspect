package studio.conspect.cast.tv.iso.library

import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.util.Locale

/** A quarantined take has an ID for deletion, never a playable file or fabricated metadata. */
internal data class LibraryRow(val id: String, val clip: IsoClipStore.Clip?, val canExportRaw: Boolean = false) {
    val shortId get() = id.take(8).uppercase(Locale.ROOT)
}

// Previews and focus are keyed by ID. Keep the published row for normal media inspection;
// a stray incomplete marker must not create a second row sharing its preview or actions.
internal fun IsoClipStore.libraryRows() = (list().map { LibraryRow(it.id, it) } +
    incompleteIds().sorted().map { id -> LibraryRow(id, null, (needsRepairBytes(id) ?: 0L) > 0L) }).distinctBy { it.id }

internal fun List<LibraryRow>.focusAfterDelete(id: String): String? {
    val index = indexOfFirst { it.id == id }
    return (getOrNull(index + 1) ?: getOrNull(index - 1))?.id
}

internal fun duration(us: Long): String =
    String.format(Locale.ROOT, "%02d:%02d", us / 60_000_000, us / 1_000_000 % 60)
