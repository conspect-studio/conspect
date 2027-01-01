package studio.conspect.cast.tv.iso.library

import android.graphics.Bitmap
import android.media.MediaMetadataRetriever
import android.os.Build
import studio.conspect.cast.tv.iso.IsoClipInfo
import studio.conspect.cast.tv.iso.IsoClipProbe
import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.io.File
import java.io.OutputStream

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
internal fun IsoClipStore.page(anchor: String?, inspect: (File) -> IsoClipInfo? = ::inspectPublished): LibraryPage {
    val rows = libraryRows().toMutableList()
    val start = rows.indexOfFirst { it.id == anchor }.coerceAtLeast(0) / PAGE_SIZE * PAGE_SIZE
    val previews = mutableMapOf<String, Preview>()
    for (index in start until minOf(start + PAGE_SIZE, rows.size)) {
        val row = rows[index]
        if (row.clip == null) continue
        val file = playbackFile(row.id)
        val info = inspect(file)
        if (info == null || (row.clip.microphone != null && info.hasAudio != row.clip.microphone)) {
            rows[index] = LibraryRow(row.id, null)
            continue
        }
        val media = runCatching { poster(file) }.getOrNull()
        previews[row.id] = Preview(file, media?.first, media?.second ?: duration(info.durationUs),
            info.width, info.height, info.hasAudio)
    }
    return LibraryPage(rows, start, previews)
}

// Publication already enforced the reservation's mic policy. Only published files can reach
// this check; old published names do not encode which of the two profiles was authorised.
private fun inspectPublished(file: File): IsoClipInfo? {
    file.inputStream().use { it.read() } // Surface storage access failures separately from a failed media check.
    return IsoClipProbe.inspect(file, false) ?: IsoClipProbe.inspect(file, true)
}

/** Disk worker. A picker may outlive the Activity, so recheck the immutable snapshot before opening it. */
internal fun IsoClipStore.openVerified(expected: IsoClipStore.Clip, audio: Boolean): IsoClipStore.ExportSource {
    check(expected.microphone == null || expected.microphone == audio)
    return openPublished(expected)
}

/** Export lane. Recheck the profile before opening the destination. */
internal fun IsoClipStore.ExportSource.copyVerified(
    audio: Boolean,
    inspect: (File, Boolean) -> IsoClipInfo? = IsoClipProbe::inspect,
    open: () -> OutputStream,
) {
    check(inspect(file, audio)?.hasAudio == audio)
    copyTo(open)
}

/** Both stages on the calling thread. */
internal fun IsoClipStore.exportVerified(
    expected: IsoClipStore.Clip,
    audio: Boolean,
    inspect: (File, Boolean) -> IsoClipInfo? = IsoClipProbe::inspect,
    open: () -> OutputStream,
) = openVerified(expected, audio).use { it.copyVerified(audio, inspect, open) }

private fun poster(file: File): Pair<Bitmap?, String?> {
    val reader = MediaMetadataRetriever()
    try {
        file.inputStream().use { reader.setDataSource(it.fd) }
        val frame = if (Build.VERSION.SDK_INT >= 27) runCatching {
            reader.getScaledFrameAtTime(0, MediaMetadataRetriever.OPTION_CLOSEST_SYNC, 480, 270)
        }.getOrNull() else null
        return frame to reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_DURATION)
            ?.toLongOrNull()?.takeIf { it > 0 }?.let { duration(it * 1000) }
    } finally {
        reader.release()
    }
}
