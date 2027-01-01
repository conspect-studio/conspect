package studio.conspect.cast.tv.iso

import android.media.MediaExtractor
import android.media.MediaFormat
import java.io.File
import java.io.IOException
import java.nio.ByteBuffer
import java.nio.channels.FileChannel

/** Reject a truncated fast-start MP4 even if its index and first sample are readable. The
 * recorder finalizes explicitly sized boxes. Skip payloads without loading a long take into RAM. */
internal fun completeIsoContainer(channel: FileChannel): Boolean {
    val length = channel.size()
    val header = ByteBuffer.allocate(8)
    fun readHeader(position: Long): Boolean {
        header.clear()
        while (header.hasRemaining()) {
            if (channel.read(header, position + header.position()) <= 0) return false
        }
        header.flip()
        return true
    }
    var offset = 0L
    var hasIndex = false
    var hasMedia = false
    var boxes = 0
    while (offset < length) {
        // Match the fragment scanner's work bound; 4096 boxes reject an ordinary long take.
        if (++boxes > studio.conspect.cast.tv.iso.store.IsoFragments.MAX_TOP_LEVEL_BOXES ||
            length - offset < 8 || !readHeader(offset)) return false
        var size = header.int.toLong() and 0xffffffffL
        val type = header.int
        val extended = size == 1L
        if (extended) {
            if (length - offset < 16 || !readHeader(offset + 8)) return false
            size = header.long
        }
        val headerSize = if (extended) 16 else 8
        if (size < headerSize || size > length - offset) return false
        when (type) {
            0x6d6f6f76 -> if (size > headerSize) hasIndex = true // moov
            0x6d646174 -> if (size > headerSize) hasMedia = true // mdat
        }
        offset += size
    }
    return hasIndex && hasMedia
}

/**
 * What MediaExtractor will report as each track's duration, read from the file's own headers (pure, JVM-testable).
 * Run 51873903508: the fragmented live ISO was written with "unknown" (0) durations, MediaExtractor reported 0,
 * [assessIso] rejected every take, and the store quarantined it. A fragmented movie must carry real spans in mdhd.
 * Null when the file is not a fragmented movie (plain MP4 is judged by MediaExtractor alone).
 */
internal fun fragmentedHeaderSpansUs(channel: FileChannel): Map<Int, Long>? {
    val layout = studio.conspect.cast.tv.iso.store.IsoFragments.scan(channel)
    if (!layout.fragmented) return null
    val d = studio.conspect.cast.tv.iso.store.IsoFragments.durations(channel, layout) ?: return null
    val ts = d.tracks.associate { it.id to it.timescale }
    return d.tracks.associate { t ->
        val b = java.nio.ByteBuffer.allocate(if (t.mdhdV1) 8 else 4)
        var at = t.mdhdDurationAt
        while (b.hasRemaining()) { if (channel.read(b, at) <= 0) break; at = t.mdhdDurationAt + b.position() }
        b.flip()
        val ticks = if (t.mdhdV1) b.long else (b.int.toLong() and 0xffffffffL)
        t.id to ticks * 1_000_000L / (ts[t.id] ?: 1L)
    }
}

/** A fragmented take is publishable only when every track has a real span in its header and in its fragments. */
internal fun fragmentedSpansOk(channel: FileChannel): Boolean {
    val header = fragmentedHeaderSpansUs(channel) ?: return true
    val frags = studio.conspect.cast.tv.iso.store.IsoFragments.durations(channel)?.trackUs() ?: return false
    return header.isNotEmpty() && header.all { (id, us) -> us > 0 && (frags[id] ?: 0) > 0 }
}

internal data class IsoTrack(
    val mime: String,
    val durationUs: Long,
    val hasSample: Boolean,
    val width: Int = 0,
    val height: Int = 0,
)

internal data class IsoClipInfo(val width: Int, val height: Int, val durationUs: Long, val hasAudio: Boolean)

/** The local recorder profile is AVC (or HEVC, the live rig's high-resolution ISO) with an optional AAC track. Unexpected sound is a consent failure. */
internal fun assessIso(tracks: List<IsoTrack>, microphone: Boolean): IsoClipInfo? {
    if (tracks.size != (if (microphone) 2 else 1)) return null
    if (tracks.any { !it.hasSample || it.durationUs <= 0 }) return null
    val video = tracks.singleOrNull { it.mime == "video/avc" || it.mime == "video/hevc" } ?: return null
    if (video.width <= 0 || video.height <= 0) return null
    if (microphone && tracks.none { it.mime == "audio/mp4a-latm" }) return null
    return IsoClipInfo(video.width, video.height, video.durationUs, microphone)
}

internal object IsoClipProbe {
    /** Run off the UI thread after recorder release. A structural check, not a full decode or continuity test. */
    fun inspect(file: File, microphone: Boolean): IsoClipInfo? = try {
        if (file.isFile) inspectForPublication(file, microphone) else null
    } catch (_: IOException) {
        null
    }

    /** A failed file open or box read isn't proof of malformed media. Let the store retry. */
    fun inspectForPublication(file: File, microphone: Boolean): IsoClipInfo? {
        return try {
            file.inputStream().use { input ->
                if (!completeIsoContainer(input.channel)) return reject("boxes")
                if (!fragmentedSpansOk(input.channel)) return reject("spans")
                val extractor = MediaExtractor()
                try {
                    // Only a local descriptor is accepted. Never interpret a filename as a URL.
                    try {
                        extractor.setDataSource(input.fd)
                    } catch (_: IOException) {
                        // MediaExtractor also reports unsupported or malformed containers this way.
                        return reject("extractor_open")
                    }
                    if (extractor.trackCount != (if (microphone) 2 else 1)) return reject("tracks=${extractor.trackCount}")
                    val sample = ByteBuffer.allocateDirect(4 * 1024 * 1024)
                    val tracks = List(extractor.trackCount) { index ->
                        val format = extractor.getTrackFormat(index)
                        val mime = format.getString(MediaFormat.KEY_MIME) ?: return null
                        val video = mime == MediaFormat.MIMETYPE_VIDEO_AVC || mime == MediaFormat.MIMETYPE_VIDEO_HEVC
                        extractor.selectTrack(index)
                        // Some muxers put the audio first. Seek each selected track independently.
                        extractor.seekTo(0, MediaExtractor.SEEK_TO_CLOSEST_SYNC)
                        sample.clear()
                        val rejection = when {
                            extractor.sampleTrackIndex != index -> "track_index"
                            extractor.sampleTime < 0 -> "sample_time"
                            video && extractor.sampleFlags and MediaExtractor.SAMPLE_FLAG_SYNC == 0 -> "sync_flag"
                            extractor.readSampleData(sample, 0) <= 0 -> "sample_read"
                            else -> null
                        }
                        if (rejection != null) reject("sample index=$index video=$video check=$rejection")
                        val readable = rejection == null
                        extractor.unselectTrack(index)
                        IsoTrack(mime, format.getLong(MediaFormat.KEY_DURATION), readable,
                            if (video) format.getInteger(MediaFormat.KEY_WIDTH) else 0,
                            if (video) format.getInteger(MediaFormat.KEY_HEIGHT) else 0)
                    }
                    assessIso(tracks, microphone) ?: reject("assess " + tracks.joinToString(";") {
                        "${it.mime},dur=${it.durationUs},sample=${it.hasSample},${it.width}x${it.height}" })
                } finally {
                    extractor.release()
                }
            }
        } catch (e: RuntimeException) {
            // An interrupted take can have missing metadata or corrupt samples. Never publish it as ready.
            reject("runtime ${e.javaClass.simpleName}")
        }
    }

    /** Why a take was quarantined, for the logs (no paths, no ids). */
    private fun reject(why: String): IsoClipInfo? {
        runCatching { android.util.Log.w("IsoClipProbe", "reject reason=$why") }
        return null
    }
}
