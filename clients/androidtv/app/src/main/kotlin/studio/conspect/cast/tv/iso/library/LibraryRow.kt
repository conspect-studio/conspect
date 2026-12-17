package studio.conspect.cast.tv.iso.library

import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.util.Locale

/** A quarantined take has an ID for deletion, never a playable file or fabricated metadata. */
internal data class LibraryRow(val id: String, val clip: IsoClipStore.Clip?) {
    val shortId get() = id.take(8).uppercase(Locale.ROOT)
}

internal fun IsoClipStore.libraryRows() = list().map { LibraryRow(it.id, it) } +
    incompleteIds().sorted().map { LibraryRow(it, null) }

internal fun List<LibraryRow>.focusAfterDelete(id: String): String? {
    val index = indexOfFirst { it.id == id }
    return (getOrNull(index + 1) ?: getOrNull(index - 1))?.id
}

internal fun duration(us: Long): String =
    String.format(Locale.ROOT, "%02d:%02d", us / 60_000_000, us / 1_000_000 % 60)
