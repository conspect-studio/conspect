package studio.conspect.cast.tv.iso

import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.MediaMuxer
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.nio.ByteBuffer

/** Control and truncated AAC track with identical picture samples. Neither file is played or exported. */
internal fun checkCoverageFixtures() {
    val instrumentation = InstrumentationRegistry.getInstrumentation()
    val cache = instrumentation.targetContext.cacheDir
    val source = File.createTempFile("coverage-", ".mp4", cache)
    try {
        instrumentation.context.assets.open("iso/tone.mp4").use { input ->
            source.outputStream().use { input.copyTo(it) }
        }
        check(IsoClipProbe.inspect(source, true) != null && audioCovered(source))
        val partial = File.createTempFile("coverage-short-", ".mp4", cache)
        try {
            shortenAudio(source, partial)
            check(IsoClipProbe.inspect(partial, true) != null && !audioCovered(partial))
        } finally {
            check(partial.delete())
        }
    } finally {
        check(source.delete())
    }
}

private fun shortenAudio(source: File, partial: File) {
    val reader = MediaExtractor()
    try {
        source.inputStream().use { reader.setDataSource(it.fd) }
        val muxer = MediaMuxer(partial.path, MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4)
        try {
            val tracks = List(reader.trackCount) { index ->
                reader.selectTrack(index)
                muxer.addTrack(reader.getTrackFormat(index))
            }
            val audio = tracks.indices.single {
                reader.getTrackFormat(it).getString(MediaFormat.KEY_MIME) == MediaFormat.MIMETYPE_AUDIO_AAC
            }
            muxer.start()
            val buffer = ByteBuffer.allocateDirect(65536)
            val info = MediaCodec.BufferInfo()
            do {
                val track = reader.sampleTrackIndex
                val pts = reader.sampleTime
                if (pts < 0 || (track == audio && pts >= 200_000)) continue
                buffer.clear()
                val size = reader.readSampleData(buffer, 0)
                check(size > 0)
                val sync = reader.sampleFlags and MediaExtractor.SAMPLE_FLAG_SYNC != 0
                info.set(0, size, pts, if (sync) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
                muxer.writeSampleData(tracks[track], buffer, info)
            } while (reader.advance())
            muxer.stop()
        } finally {
            muxer.release()
        }
    } finally {
        reader.release()
    }
}
