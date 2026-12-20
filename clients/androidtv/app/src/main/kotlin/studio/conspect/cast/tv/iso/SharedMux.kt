package studio.conspect.cast.tv.iso

import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.MediaMetadataRetriever
import android.media.MediaMuxer
import android.os.Build
import java.io.File
import java.nio.ByteBuffer

/** Worker request times, not exposure or microphone hardware timestamps. No drift correction. */
internal class SharedMuxClock(videoNs: Long, audioNs: Long, private val durationUs: Long) {
    init { require(videoNs > 0 && audioNs > 0 && durationUs > 0) }
    private val offset = (audioNs - videoNs) / 1000
    fun audio(pts: Long): Long? {
        require(pts >= 0 && pts <= Long.MAX_VALUE - maxOf(offset, 0))
        return (pts + offset).takeIf { it in 0 until durationUs }
    }
}

/** The staging extractor must account for every packet submitted by SharedAac,
 * not just the ones inside the video window. Never count an interleave peek twice. */
internal fun accountsForAac(encoded: Int, written: Long, trimmed: Long) =
    encoded > 0 && written > 0 && trimmed >= 0 && encoded.toLong() - trimmed == written

internal fun accountsForVideo(indexed: String?, written: Long) =
    written > 0 && (indexed == null || indexed.toLongOrNull() == written)

/** MediaRecorder does not expose a packet counter. Compare against the private
 * AVC track's index when available, never sensor callbacks or nominal fps. */
internal fun indexedPictures(video: File): String? {
    if (Build.VERSION.SDK_INT < 28) return null
    val reader = MediaMetadataRetriever()
    try {
        video.inputStream().use { reader.setDataSource(it.fd) }
        return reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_VIDEO_FRAME_COUNT)
    } finally { reader.release() }
}

/** Off-main, after both writers close. Only caller-owned private inputs from the same take.
 * Write a freshly reserved sibling; never overwrite or remove either original, even on low space. */
internal fun muxSharedTake(video: File, audio: File, output: File, videoNs: Long, audioNs: Long, encodedPackets: Int) {
    val dir = requireNotNull(video.parentFile)
    require(audio.parentFile == dir && audio != video)
    require(output.parentFile == dir && output != video && output != audio && output.canonicalFile == output &&
        output.isFile && output.length() == 0L)
    val clip = requireNotNull(IsoClipProbe.inspect(video, false))
    val indexed = indexedPictures(video)
    val clock = SharedMuxClock(videoNs, audioNs, clip.durationUs)
    var writtenPictures = 0L
    var writtenPackets = 0L
    var trimmedPackets = 0L
    var success = false
    try {
        withTrack(video, MediaFormat.MIMETYPE_VIDEO_AVC) { picture, avc ->
            withTrack(audio, MediaFormat.MIMETYPE_AUDIO_AAC) { sound, aac ->
                require(aac.getInteger(MediaFormat.KEY_SAMPLE_RATE) == 48_000 && aac.getInteger(MediaFormat.KEY_CHANNEL_COUNT) == 1)
                val mux = MediaMuxer(output.path, MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4)
                try {
                    if (avc.containsKey(MediaFormat.KEY_ROTATION)) mux.setOrientationHint(avc.getInteger(MediaFormat.KEY_ROTATION))
                    val v = mux.addTrack(avc)
                    val a = mux.addTrack(aac)
                    mux.start()
                    val bytes = ByteBuffer.allocateDirect(4 * 1024 * 1024)
                    val info = MediaCodec.BufferInfo()
                    var lastV = -1L
                    var lastA = -1L
                    while (picture.sampleTrackIndex >= 0 || sound.sampleTrackIndex >= 0) {
                        val pts = if (sound.sampleTrackIndex < 0) null else clock.audio(sound.sampleTime)
                        if (pts == null && sound.sampleTrackIndex >= 0) {
                            trimmedPackets++
                            sound.advance()
                            continue
                        }
                        val isVideo = pts == null || (picture.sampleTrackIndex >= 0 && picture.sampleTime <= pts)
                        val track = if (isVideo) picture else sound
                        val time = if (isVideo) track.sampleTime else checkNotNull(pts)
                        check(time > (if (isVideo) lastV else lastA))
                        if (isVideo) lastV = time else lastA = time
                        val sync = track.sampleFlags and MediaExtractor.SAMPLE_FLAG_SYNC != 0
                        bytes.clear()
                        val size = track.readSampleData(bytes, 0)
                        check(size in 1..bytes.capacity())
                        info.set(0, size, time, if (sync) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
                        mux.writeSampleData(if (isVideo) v else a, bytes, info)
                        if (isVideo) writtenPictures++ else writtenPackets++
                        track.advance()
                    }
                    check(lastV > 0 && lastA > 0)
                    check(accountsForVideo(indexed, writtenPictures))
                    check(accountsForAac(encodedPackets, writtenPackets, trimmedPackets))
                    mux.stop()
                } finally { mux.release() }
            }
        }
        check(IsoClipProbe.inspect(output, true) != null)
        // A jointly shortened file can still have excellent A/V coverage. Reconcile
        // against actual submissions, excluding AAC intentionally trimmed above.
        check(inspectCoverage(output) { it.matchesMux(writtenPictures, writtenPackets) })
        success = true
    } finally {
        if (!success) output.delete()
    }
}

private fun withTrack(file: File, mime: String, use: (MediaExtractor, MediaFormat) -> Unit) {
    val track = MediaExtractor()
    try {
        file.inputStream().use { track.setDataSource(it.fd) }
        require(track.trackCount == 1)
        val format = track.getTrackFormat(0)
        require(format.getString(MediaFormat.KEY_MIME) == mime)
        track.selectTrack(0)
        use(track, format)
    } finally { track.release() }
}
