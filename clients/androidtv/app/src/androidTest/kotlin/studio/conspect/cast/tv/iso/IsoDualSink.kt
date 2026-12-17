package studio.conspect.cast.tv.iso

import android.graphics.ImageFormat
import android.media.ImageReader
import android.media.MediaCodec
import android.media.MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible
import android.media.MediaExtractor
import android.media.MediaFormat
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import androidx.test.platform.app.InstrumentationRegistry
import studio.conspect.cast.tv.iso.camera.LocalLiveVideo
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/** Test-only consumer. Never retain, copy, display, or transmit camera images. */
internal class IsoDualSink(val reverse: IsoReverseProof? = null) : AutoCloseable {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val reader = ImageReader.newInstance(1280, 720, ImageFormat.YUV_420_888, 3)
    private val thread = HandlerThread("iso-yuv-drain").apply { start() }
    private val handler = Handler(thread.looper)
    private val raw = AtomicInteger()
    private val accepted = AtomicInteger()
    private val failed = AtomicBoolean()
    private val confirmed = AtomicBoolean()
    private val detached = CountDownLatch(1)
    private val live = LocalLiveVideo(reader.surface) { ok ->
        if (detached.count == 0L) failed.set(true)
        confirmed.set(ok)
        detached.countDown()
    }
    private var startNs = 0L
    private var detachUs = 0L
    private var drained = 0
    private var acceptedAtDrain = 0

    private fun stage(value: String) = instrumentation.sendStatus(2, Bundle().apply { putString("iso_stage", value) })

    fun begin(): LocalLiveVideo {
        stage(if (reverse == null) "dual-open" else "reverse-open")
        reader.setOnImageAvailableListener({ source ->
            try {
                // Count all deliveries, even queued buffers after stop. Only the open gate counts as live.
                source.acquireNextImage()?.use { image ->
                    raw.incrementAndGet()
                    if (image.width != 1280 || image.height != 720 || image.format != ImageFormat.YUV_420_888) failed.set(true)
                    if (live.acceptingFrames) {
                        accepted.incrementAndGet()
                        reverse?.accept(image)
                    }
                }
            } catch (_: RuntimeException) {
                failed.set(true)
            }
        }, handler)
        startNs = SystemClock.elapsedRealtimeNanos()
        return live
    }

    fun awaitFrames() {
        stage(if (reverse == null) "dual-frames" else "reverse-both")
        val initial = accepted.get()
        val deadline = SystemClock.elapsedRealtime() + 15_000
        while (accepted.get() - initial < 10) {
            check(!failed.get() && live.acceptingFrames && SystemClock.elapsedRealtime() < deadline)
            SystemClock.sleep(50)
        }
    }

    fun detach() {
        stage("dual-detach")
        check(detached.count == 1L)
        instrumentation.runOnMainSync { live.stop() }
        check(!live.acceptingFrames && detached.await(15, SECONDS) && confirmed.get())
        // The first MP4 frame cannot predate begin(). This overestimates the detach offset on the clip timeline.
        detachUs = (SystemClock.elapsedRealtimeNanos() - startNs) / 1000
        stage("dual-quiet")
        SystemClock.sleep(500) // allow in-flight buffers to drain, then require silence for the entire local-only window
        barrier()
        acceptedAtDrain = accepted.get()
        drained = raw.get()
    }

    private fun barrier() {
        val done = CountDownLatch(1)
        check(handler.post(done::countDown) && done.await(5, SECONDS) && !failed.get())
    }

    private fun checkQuiet() {
        barrier()
        check(confirmed.get() && !live.acceptingFrames && accepted.get() == acceptedAtDrain && raw.get() == drained)
    }

    fun assertGate(open: Boolean) = check(live.acceptingFrames == open && !failed.get())

    fun verifyReverseClosed(file: File): String {
        stage("reverse-closed")
        check(detached.await(5, SECONDS) && confirmed.get() && !live.acceptingFrames)
        barrier()
        acceptedAtDrain = accepted.get()
        drained = raw.get()
        SystemClock.sleep(500)
        checkQuiet()
        return checkNotNull(reverse).verify(file)
    }

    fun beforeStop() {
        checkQuiet()
        stage("dual-stop")
    }

    fun verify(file: File): String {
        checkQuiet()
        stage("dual-probe")
        val clip = checkNotNull(IsoClipProbe.inspect(file, false))
        check(!clip.hasAudio && clip.width == 1280 && clip.height == 720 && clip.durationUs >= detachUs + 1_000_000)
        check(IsoClipProbe.inspect(file, true) == null)
        stage("dual-decode")
        val extractor = MediaExtractor()
        try {
            file.inputStream().use { extractor.setDataSource(it.fd) }
            check(extractor.trackCount == 1)
            extractor.selectTrack(0)
            val format = extractor.getTrackFormat(0)
            check(format.getString(MediaFormat.KEY_MIME) == MediaFormat.MIMETYPE_VIDEO_AVC)
            format.setInteger(MediaFormat.KEY_COLOR_FORMAT, COLOR_FormatYUV420Flexible)
            val decoder = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            try {
                decoder.configure(format, null, null, 0)
                decoder.start()
                val (count, lastUs) = decodeLate(extractor, decoder)
                check(lastUs <= clip.durationUs)
                checkQuiet()
                instrumentation.sendStatus(2, Bundle().apply {
                    putString("iso_dual", "$acceptedAtDrain,$drained,${raw.get()},$detachUs,$count,$lastUs")
                })
            } finally {
                decoder.release()
            }
        } finally {
            extractor.release()
        }
        return "${clip.durationUs},${clip.width}x${clip.height}"
    }

    // Decode from the first sync sample, not a nearest-frame seek that could return an earlier frame.
    private fun decodeLate(extractor: MediaExtractor, decoder: MediaCodec): Pair<Int, Long> {
        val firstUs = extractor.sampleTime
        check(firstUs >= 0)
        val deadline = SystemClock.elapsedRealtime() + 45_000
        val info = MediaCodec.BufferInfo()
        var eos = false
        var lastUs = -1L
        var count = 0
        while (SystemClock.elapsedRealtime() < deadline) {
            if (!eos) {
                val index = decoder.dequeueInputBuffer(10_000)
                if (index >= 0) {
                    val size = extractor.readSampleData(checkNotNull(decoder.getInputBuffer(index)), 0)
                    if (size < 0) {
                        decoder.queueInputBuffer(index, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                        eos = true
                    } else {
                        decoder.queueInputBuffer(index, 0, size, extractor.sampleTime, 0)
                        extractor.advance()
                    }
                }
            }
            val output = decoder.dequeueOutputBuffer(info, 10_000)
            if (output < 0) continue
            try {
                val pts = info.presentationTimeUs - firstUs
                if (info.size > 0 && pts >= detachUs + 1_000_000 && pts > lastUs) {
                    checkNotNull(decoder.getOutputImage(output)).use { image ->
                        check(image.cropRect.width() == 1280 && image.cropRect.height() == 720)
                        check(image.planes.first().buffer.hasRemaining())
                    }
                    count++
                    lastUs = pts
                }
                if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) {
                    check(count >= 2)
                    return count to lastUs
                }
            } finally {
                decoder.releaseOutputBuffer(output, false)
            }
        }
        error("dual decode timed out")
    }

    override fun close() {
        reader.setOnImageAvailableListener(null, null)
        thread.quitSafely()
        thread.join(5000)
        reader.close()
        check(!thread.isAlive && !failed.get())
    }
}
