package studio.conspect.cast.tv.iso.library

import android.graphics.Bitmap
import android.media.MediaMetadataRetriever
import android.os.Build
import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.io.File

internal const val PAGE_SIZE = 8

internal data class LibraryPage(
    val rows: List<LibraryRow>,
    val start: Int,
    val previews: Map<String, Preview>,
)

internal data class Preview(
    val file: File,
    val frame: Bitmap? = null,
    val length: String? = null,
    val width: Int? = null,
    val height: Int? = null,
    val audio: Boolean? = null,
)

/** Controller disk worker only. Decode at most one page, never full-resolution frames. */
internal fun IsoClipStore.page(anchor: String?): LibraryPage {
    val rows = libraryRows()
    val start = rows.indexOfFirst { it.id == anchor }.coerceAtLeast(0) / PAGE_SIZE * PAGE_SIZE
    val previews = rows.drop(start).take(PAGE_SIZE).filter { it.clip != null }.associate { row ->
        val file = playbackFile(row.id)
        row.id to runCatching { preview(file) }.getOrDefault(Preview(file))
    }
    return LibraryPage(rows, start, previews)
}

private fun preview(file: File): Preview {
    val reader = MediaMetadataRetriever()
    try {
        file.inputStream().use { reader.setDataSource(it.fd) }
        val frame = if (Build.VERSION.SDK_INT >= 27) runCatching {
            reader.getScaledFrameAtTime(0, MediaMetadataRetriever.OPTION_CLOSEST_SYNC, 480, 270)
        }.getOrNull() else null
        return Preview(
            file, frame,
            reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_DURATION)?.toLongOrNull()?.let { duration(it * 1000) },
            reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_VIDEO_WIDTH)?.toIntOrNull(),
            reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_VIDEO_HEIGHT)?.toIntOrNull(),
            reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_HAS_AUDIO) == "yes",
        )
    } finally {
        reader.release()
    }
}
