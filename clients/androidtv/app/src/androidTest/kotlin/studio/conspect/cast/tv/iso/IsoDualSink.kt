package studio.conspect.cast.tv.iso

import android.graphics.ImageFormat
import android.media.Image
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
import studio.conspect.cast.tv.iso.camera.FrameHandoff
import studio.conspect.cast.tv.iso.camera.LocalLiveVideo
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/** Test-only local borrower. Codec inputs stay in memory; no display, persistence or transmission. */
internal class IsoDualSink(val reverse: IsoReverseProof? = null, val consumerLoss: Boolean = false,
                          private val videoOnly: Boolean = false) : AutoCloseable {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val reader = ImageReader.newInstance(1280, 720, ImageFormat.YUV_420_888, 3)
    private val thread = HandlerThread("iso-yuv-drain").apply { start() }
    private val handler = Handler(thread.looper)
    private val consumer = HandlerThread("iso-yuv-consumer").apply { start() }
    private val downstream = Handler(consumer.looper)
    private val stalled = CountDownLatch(1)
    private val drainedWhileStalled = CountDownLatch(10)
    private val raw = AtomicInteger()
    private val accepted = AtomicInteger()
    private val failed = AtomicBoolean()
    private val inject = AtomicBoolean()
    private val lostAt = AtomicInteger(-1)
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
    private var encoder: SecondaryAvcProof? = null
    private val handoff = FrameHandoff<Image>(live, { downstream.post(it) }) { image ->
        if (reverse == null && stalled.count != 0L) {
            // Hold a real image until ten more arrive. An inline consumer would deadlock.
            stalled.countDown()
            if (!drainedWhileStalled.await(5, SECONDS)) failed.set(true)
        }
        if (live.acceptingFrames) {
            // A real borrowed image, after confirmed codec output. Only FrameHandoff may handle this loss.
            if (inject.compareAndSet(true, false)) {
                lostAt.set(accepted.get())
                throw IllegalStateException("synthetic consumer loss")
            }
            if (lostAt.get() >= 0) failed.set(true)
            try {
                reverse?.accept(image)
                encoder?.offer(image) { live.acceptingFrames }
            } catch (failure: RuntimeException) {
                failed.set(true)
                throw failure
            }
            accepted.incrementAndGet()
        }
    }

    private fun stage(value: String) {
        if (!videoOnly) instrumentation.sendStatus(2, Bundle().apply { putString("iso_stage", value) })
    }

    fun sourceCounters(): String {
        check(videoOnly)
        checkQuiet()
        val probe = checkNotNull(encoder)
        return "$acceptedAtDrain,${probe.frames},${probe.decodedFrames},${probe.decodedSpanUs}"
    }

    fun begin(): LocalLiveVideo {
        stage(if (reverse == null) "dual-open" else "reverse-open")
        if (reverse == null) {
            encoder = SecondaryAvcProof()
            checkNotNull(encoder).start()
        }
        reader.setOnImageAvailableListener({ source ->
            try {
                // Count all deliveries, even queued buffers after stop. Only the open gate counts as live.
                source.acquireNextImage()?.let { image ->
                    raw.incrementAndGet()
                    if (stalled.count == 0L) drainedWhileStalled.countDown()
                    try {
                        if (image.width != 1280 || image.height != 720 || image.format != ImageFormat.YUV_420_888) failed.set(true)
                    } finally {
                        handoff.offer(image)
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
        while (accepted.get() - initial < 10 || (reverse == null && checkNotNull(encoder).run {
                frames < 5 || decodedFrames < 3 || decodedSpanUs < 100_000
            })) {
            check(!failed.get() && live.acceptingFrames && SystemClock.elapsedRealtime() < deadline)
            SystemClock.sleep(50)
        }
        if (reverse == null) {
            check(drainedWhileStalled.count == 0L && !failed.get())
            stage("dual-avc")
        }
    }

    fun detach(revoke: () -> Unit = { live.stop() }) {
        check(detached.count == 1L)
        if (consumerLoss) {
            stage("dual-consumer-loss")
            inject.set(true)
            check(detached.await(15, SECONDS) && lostAt.get() >= 10)
        } else {
            stage("dual-detach")
            instrumentation.runOnMainSync { revoke() }
        }
        awaitDetached()
    }

    /** A lifecycle stop must retire the source by itself. Do not inject a second stop. */
    fun awaitDetached() {
        check(!live.acceptingFrames && detached.await(15, SECONDS) && confirmed.get())
        // The first MP4 frame cannot predate begin(). This overestimates the detach offset on the clip timeline.
        detachUs = (SystemClock.elapsedRealtimeNanos() - startNs) / 1000
        stage("dual-quiet")
        SystemClock.sleep(500) // allow in-flight buffers to drain, then require silence for the entire local-only window
        barrier()
        acceptedAtDrain = accepted.get()
        drained = raw.get()
        if (consumerLoss) check(acceptedAtDrain == lostAt.get() && drained > acceptedAtDrain)
    }

    private fun barrier() {
        val done = CountDownLatch(1)
        check(handler.post { if (!downstream.post(done::countDown)) failed.set(true) })
        check(done.await(5, SECONDS) && !failed.get())
    }

    private fun checkQuiet() {
        barrier()
        check(confirmed.get() && !live.acceptingFrames && accepted.get() == acceptedAtDrain && raw.get() == drained)
    }

    fun assertGate(open: Boolean) = check(live.acceptingFrames == open && !failed.get())

    fun decodedCount(): Int {
        assertGate(true)
        return checkNotNull(encoder).decodedFrames
    }

    fun submittedCount(): Int {
        assertGate(true)
        return checkNotNull(encoder).submittedFrames
    }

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
                val (count, lastUs) = decodeLate(extractor, decoder, indexedPictures(file))
                check(lastUs <= clip.durationUs)
                checkQuiet()
                instrumentation.sendStatus(2, Bundle().apply {
                    val probe = checkNotNull(encoder)
                    putString("iso_dual", listOf(acceptedAtDrain, drained, raw.get(), detachUs, count, lastUs,
                        probe.frames, probe.decodedFrames, probe.decodedSpanUs).joinToString(","))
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
    private fun decodeLate(extractor: MediaExtractor, decoder: MediaCodec, indexed: String?): Pair<Int, Long> {
        val firstUs = extractor.sampleTime
        check(firstUs >= 0)
        val deadline = SystemClock.elapsedRealtime() + 45_000
        val info = MediaCodec.BufferInfo()
        // Match by PTS, not submission order: AVC may contain reordered pictures.
        // Two good late frames alone would miss a dropped picture elsewhere.
        val pending = mutableSetOf<Long>()
        var submitted = 0L
        var previousOutput = -1L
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
                        val time = extractor.sampleTime
                        check(size > 0 && time >= 0 && pending.add(time))
                        decoder.queueInputBuffer(index, 0, size, time, 0)
                        submitted++
                        extractor.advance()
                    }
                }
            }
            val output = decoder.dequeueOutputBuffer(info, 10_000)
            if (output < 0) continue
            try {
                if (info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) {
                    val time = info.presentationTimeUs
                    check(time > previousOutput && pending.remove(time))
                    previousOutput = time
                    checkNotNull(decoder.getOutputImage(output)).use { image ->
                        check(image.cropRect.width() == 1280 && image.cropRect.height() == 720)
                        check(image.planes.first().buffer.hasRemaining())
                    }
                    val pts = time - firstUs
                    if (pts >= detachUs + 1_000_000 && pts > lastUs) {
                        count++
                        lastUs = pts
                    }
                }
                if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) {
                    check(eos && pending.isEmpty() && accountsForVideo(indexed, submitted))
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
        live.stop()
        reader.setOnImageAvailableListener(null, null)
        thread.quitSafely()
        thread.join(5000)
        consumer.quitSafely()
        consumer.join(6000)
        check(!thread.isAlive && !consumer.isAlive)
        try { encoder?.close() } finally { reader.close() }
        check(!failed.get())
    }
}
