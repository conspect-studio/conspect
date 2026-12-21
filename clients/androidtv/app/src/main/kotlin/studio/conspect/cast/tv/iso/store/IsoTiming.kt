package studio.conspect.cast.tv.iso.store

import android.media.MediaExtractor
import android.media.MediaFormat
import studio.conspect.cast.tv.iso.accountsForVideo
import studio.conspect.cast.tv.iso.camera.SensorClock
import studio.conspect.cast.tv.iso.indexedPictures
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.security.MessageDigest

/** Presentation times in extractor order, not a reconstructed constant-rate timecode. */
internal data class PtsBreak(val sampleIndex: Long, val deltaUs: Long)
internal data class MediaClock(
    val firstUs: Long, val lastUs: Long, val frames: Long, val gaps: Long, val regressions: Long,
    val breaks: List<PtsBreak>,
)

internal class MediaTimeline {
    private var first = -1L
    private var last = -1L
    private var count = 0L
    private var gaps = 0L
    private var regressions = 0L
    private val breaks = mutableListOf<PtsBreak>()

    fun sample(ptsUs: Long) {
        require(ptsUs >= 0)
        if (count == 0L) first = ptsUs else {
            val delta = ptsUs - last
            // 1.5 nominal frame intervals. Reordering is not proof of dropped frames.
            if (delta <= 0 || delta > 50_000) {
                if (delta <= 0) regressions++ else gaps++
                if (breaks.size < 32) breaks.add(PtsBreak(count, delta))
            }
        }
        count++
        last = ptsUs
    }

    fun snapshot(indexed: String? = null): MediaClock {
        check(accountsForVideo(indexed, count))
        return MediaClock(first, last, count, gaps, regressions, breaks.toList())
    }
}

/** Verify presentation order across an explicit copy. A matching sidecar prefix alone
 * cannot establish equality; compare each sample without retaining the full timeline. */
internal class PresentationAudit {
    private val timeline = MediaTimeline()
    private var previous = -1L
    var minDeltaUs = Long.MAX_VALUE
        private set
    var maxDeltaUs = Long.MIN_VALUE
        private set

    fun compare(originalUs: Long, copyUs: Long) {
        check(originalUs == copyUs && originalUs >= 0)
        if (previous >= 0) {
            val delta = originalUs - previous
            minDeltaUs = minOf(minDeltaUs, delta)
            maxDeltaUs = maxOf(maxDeltaUs, delta)
        }
        timeline.sample(originalUs)
        previous = originalUs
    }

    fun snapshot() = timeline.snapshot().also { check(it.frames >= 2) }
}

/** Keep only intervals. Neither device clock origin nor a clock-domain claim belongs on disk. */
internal data class SensorSummary(
    val spanNs: Long, val workerDurationNs: Long, val frames: Long, val gaps: Long, val regressions: Long,
)

internal fun SensorClock.summary() = SensorSummary(
    lastNs - firstNs, stopElapsedNs - startElapsedNs, frames, gaps, regressions,
)

/** No mapping from sample zero to the first sensor callback is assumed. Private, not an API. */
internal data class IsoTiming(
    val clipId: String, val cameraId: String, val fps: Int, val sensor: SensorSummary, val media: MediaClock,
) {
    val quality = "DEVICE_UNSYNCHRONISED"

    companion object {
        /** Call after validation on the store worker. Never decode pixels or inspect audio samples. */
        fun scan(file: File): MediaClock {
            val timeline = MediaTimeline()
            val reader = MediaExtractor()
            try {
                file.inputStream().use { reader.setDataSource(it.fd) }
                val video = (0 until reader.trackCount).single {
                    reader.getTrackFormat(it).getString(MediaFormat.KEY_MIME) == "video/avc"
                }
                reader.selectTrack(video)
                do {
                    check(reader.sampleTrackIndex == video)
                    timeline.sample(reader.sampleTime)
                } while (reader.advance())
            } finally {
                reader.release()
            }
            // An early extractor EOF can look like a clean timeline. Omit the
            // supplemental record on known mismatch; never change the saved clip.
            return timeline.snapshot(indexedPictures(file))
        }
    }
}

/** Versioned binary sidecar with a checksum for accidental corruption, not authentication. */
internal object TimingRecord {
    const val NAME = "timing.v1"
    const val TEMP = "timing.pending"
    private const val VERSION = 2
    private const val HASH = 32
    private const val LIMIT = 4096

    fun write(dir: File, clip: IsoClipStore.Clip, timing: IsoTiming) {
        require(timing.clipId == clip.id && timing.cameraId.isNotBlank() && timing.cameraId.length <= 256)
        require(timing.fps == 30 && timing.media.breaks.size <= 32)
        val buffer = ByteArrayOutputStream()
        DataOutputStream(buffer).use { out ->
            out.writeInt(VERSION)
            out.writeUTF(clip.id)
            out.writeLong(clip.bytes)
            out.writeLong(clip.modifiedAtMillis)
            out.writeUTF(timing.cameraId)
            out.writeInt(timing.fps)
            out.writeUTF(timing.quality)
            with(timing.sensor) {
                listOf(spanNs, workerDurationNs, frames, gaps, regressions).forEach(out::writeLong)
            }
            with(timing.media) {
                listOf(firstUs, lastUs, frames, gaps, regressions).forEach(out::writeLong)
                out.writeInt(breaks.size)
                breaks.forEach { out.writeLong(it.sampleIndex); out.writeLong(it.deltaUs) }
            }
        }
        val bytes = buffer.toByteArray()
        check(bytes.size + HASH <= LIMIT)
        val target = File(dir, NAME)
        val temp = File(dir, TEMP)
        check(!target.exists() && temp.createNewFile())
        try {
            temp.outputStream().use { stream ->
                stream.write(bytes)
                stream.write(MessageDigest.getInstance("SHA-256").digest(bytes))
                stream.fd.sync()
            }
            check(temp.renameTo(target))
        } finally {
            temp.delete()
        }
    }

    fun read(dir: File, clip: IsoClipStore.Clip): IsoTiming? {
        val file = File(dir, NAME)
        if (!file.isFile || file.canonicalFile != file || file.length() !in (HASH + 1L)..LIMIT.toLong()) return null
        val bytes = ByteArray(file.length().toInt())
        DataInputStream(file.inputStream()).use { it.readFully(bytes); check(it.read() == -1) }
        val size = bytes.size - HASH
        val checksum = MessageDigest.getInstance("SHA-256").digest(bytes.copyOf(size))
        if (!checksum.contentEquals(bytes.copyOfRange(size, bytes.size))) return null
        return DataInputStream(ByteArrayInputStream(bytes, 0, size)).use { input ->
            check(input.readInt() == VERSION && input.readUTF() == clip.id)
            check(input.readLong() == clip.bytes && input.readLong() == clip.modifiedAtMillis)
            val camera = input.readUTF()
            val fps = input.readInt()
            val quality = input.readUTF()
            val sensor = SensorSummary(input.readLong(), input.readLong(), input.readLong(), input.readLong(), input.readLong())
            val media = MediaClock(input.readLong(), input.readLong(), input.readLong(), input.readLong(), input.readLong(),
                List(input.readInt().also { check(it in 0..32) }) { PtsBreak(input.readLong(), input.readLong()) })
            val result = IsoTiming(clip.id, camera, fps, sensor, media)
            check(quality == result.quality && fps == 30 && camera.isNotBlank() && input.read() == -1)
            result
        }
    }
}
