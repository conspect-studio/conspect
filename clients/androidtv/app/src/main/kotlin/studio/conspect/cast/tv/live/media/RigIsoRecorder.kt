package studio.conspect.cast.tv.live.media

import android.graphics.ImageFormat
import android.media.Image
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.MediaMuxer
import android.os.Handler
import android.os.HandlerThread
import studio.conspect.cast.tv.iso.IsoCapacity
import studio.conspect.cast.tv.iso.camera.copyPlane
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

/**
 * The ISO recording inside the live rig (#1070 (b)): its own AVC encoder at its own size and bitrate
 * ([IsoCapacity.VIDEO_BITS]) and its own AAC encoder, muxed into one MP4 on this phone. It shares only the camera
 * frames and mic blocks with live; live step-downs, reconnects, renewals, mute for live and held states never touch
 * it (the rig replaces only the live encoder). Not a network path: nothing here is ever sent.
 *
 * Threads: frames and PCM come in on the source threads, never waiting (a busy encoder drops, counted); both codecs
 * and the muxer run on one "rig-iso" thread, so the muxer is single-threaded. [finish] ends both streams (EOS), waits
 * for the encoders to drain, and closes the muxer (moov written).
 */
internal class RigIsoRecorder(
    file: File,
    private val width: Int,
    private val height: Int,
    private val fps: Int,
    /** The person's microphone opt-in for this take: no mic, no audio track (and the store name says so). */
    private val microphone: Boolean,
    rotationDegrees: Int,
    /** Capture ns → stamp µs (the rig's session clock, one track), or null to drop. Called on the frame thread. */
    private val stamp: (Long) -> Long?,
    private val onError: (Exception) -> Unit,
    private val videoBits: Int = IsoCapacity.VIDEO_BITS,
    private val audioBits: Int = IsoCapacity.AUDIO_BITS,
) {
    private val thread = HandlerThread("rig-iso").apply { start() }
    private val handler = Handler(thread.looper)
    private val video: MediaCodec
    private val audio: MediaCodec?
    private val muxer = MediaMuxer(file.path, MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4)
    private val freeVideo = LinkedBlockingQueue<Int>()
    private val freeAudio = ArrayDeque<Int>()
    private val pendingPcm = ArrayDeque<Pair<ShortArray, Long>>()
    private var videoTrack = -1
    private var audioTrack = -1
    private var muxing = false
    /** Samples that arrived before the muxer could start (both formats known): bounded, then dropped and counted. */
    private val early = ArrayDeque<Triple<Boolean, ByteArray, MediaCodec.BufferInfo>>()
    private var lastAudioUs = -1L
    @Volatile private var accepting = true
    @Volatile private var failed = false
    private val videoDone = CountDownLatch(1)
    private val audioDone = CountDownLatch(if (microphone) 1 else 0)

    @Volatile var framesIn = 0L
        private set
    /** Frames refused because the ISO encoder had no free input (it is slower than the camera). */
    @Volatile var framesDropped = 0L
        private set
    @Volatile var videoSamples = 0L
        private set
    @Volatile var audioSamples = 0L
        private set
    @Volatile var bytes = 0L
        private set

    init {
        require(width % 2 == 0 && height % 2 == 0 && fps in 1..60)
        muxer.setOrientationHint(rotationDegrees)
        val cfg = LiveVideoConfig(width, height, fps, videoBits)
        val name = pickAvcEncoder(cfg)
        video = if (name != null) MediaCodec.createByCodecName(name) else MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        video.setCallback(VideoCallback(), handler)
        video.configure(MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible)
            setInteger(MediaFormat.KEY_BIT_RATE, videoBits)
            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
        }, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        audio = if (microphone) MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_AAC).also { a ->
            a.setCallback(AudioCallback(), handler)
            a.configure(MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_AAC, LiveAudioEncoder.RATE, 1).apply {
                setInteger(MediaFormat.KEY_AAC_PROFILE, MediaCodecInfo.CodecProfileLevel.AACObjectLC)
                setInteger(MediaFormat.KEY_BIT_RATE, audioBits)
                setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, LiveAudioEncoder.BLOCK * 2 * 2)
            }, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        } else null
        video.start()
        audio?.start()
    }

    /** Camera thread. Borrow [image] only until return; never waits (a camera buffer must not be held). */
    fun offerImage(image: Image): Boolean {
        if (image.format != ImageFormat.YUV_420_888 || image.width < width || image.height < height) {
            framesDropped++; return false
        }
        val src = image.planes
        val same = image.width == width && image.height == height
        return offerFilled(image.timestamp, waitMs = 0) { dst ->
            for (i in 0..2) {
                val d = if (i == 0) 1 else 2
                if (same) copyPlane(src[i].buffer, src[i].rowStride, src[i].pixelStride, dst[i].buffer, dst[i].rowStride, dst[i].pixelStride,
                    width / d, height / d)
                else studio.conspect.cast.tv.iso.camera.scalePlane(src[i].buffer, src[i].rowStride, src[i].pixelStride,
                    image.width / d, image.height / d, dst[i].buffer, dst[i].rowStride, dst[i].pixelStride, width / d, height / d)
            }
        }
    }

    /** As [offerImage] with the caller filling the planes (a synthetic source). */
    fun offerFilled(timestampNs: Long, waitMs: Long = 500L / fps, fill: (Array<Image.Plane>) -> Unit): Boolean {
        if (!accepting || failed) return false
        framesIn++
        val pts = stamp(timestampNs) ?: run { framesDropped++; return false }
        val index = freeVideo.poll() ?: (if (waitMs > 0) freeVideo.poll(waitMs, TimeUnit.MILLISECONDS) else null)
            ?: run { framesDropped++; return false }
        return try {
            val target = video.getInputImage(index) ?: run { freeVideo.add(index); framesDropped++; return false }
            fill(target.planes)
            if (!accepting) { freeVideo.add(index); return false }
            video.queueInputBuffer(index, 0, width * height * 3 / 2, pts, 0)
            true
        } catch (e: IllegalStateException) { fail(e); false }
    }

    /** Mic thread. One 1024-sample block on the session clock. Bounded: the oldest is dropped first. */
    fun pushPcm(pcm: ShortArray, ptsUs: Long) {
        if (audio == null || !accepting) return
        handler.post {
            if (!accepting) return@post
            if (pendingPcm.size >= 32) pendingPcm.removeFirst()
            pendingPcm.addLast(pcm to ptsUs)
            feedAudio()
        }
    }

    private fun feedAudio() {
        val a = audio ?: return
        while (freeAudio.isNotEmpty() && pendingPcm.isNotEmpty()) {
            val (pcm, pts) = pendingPcm.removeFirst()
            val index = freeAudio.removeFirst()
            try {
                val buf = checkNotNull(a.getInputBuffer(index)); buf.clear()
                val n = minOf(pcm.size, buf.capacity() / 2)
                buf.asShortBuffer().put(pcm, 0, n)
                a.queueInputBuffer(index, 0, n * 2, pts, 0)
            } catch (e: Exception) { fail(e); return }
        }
    }

    private fun fail(e: Exception) {
        if (failed) return
        failed = true
        videoDone.countDown(); audioDone.countDown()
        onError(e)
    }

    private fun write(isVideo: Boolean, c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
        try {
            val eos = info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0
            val buf = c.getOutputBuffer(index)
            if (buf != null && info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) {
                // AAC PTS must not go backwards in the file: a repeated stamp is nudged by 1 µs.
                if (!isVideo) { if (info.presentationTimeUs <= lastAudioUs) info.presentationTimeUs = lastAudioUs + 1; lastAudioUs = info.presentationTimeUs }
                if (muxing) {
                    buf.position(info.offset); buf.limit(info.offset + info.size)
                    muxer.writeSampleData(if (isVideo) videoTrack else audioTrack, buf, info)
                    counted(isVideo, info.size)
                } else if (early.size < 240) {
                    val bytes = ByteArray(info.size); buf.position(info.offset); buf.get(bytes)
                    early.addLast(Triple(isVideo, bytes, MediaCodec.BufferInfo().apply { set(0, info.size, info.presentationTimeUs, info.flags) }))
                } else if (isVideo) framesDropped++
            }
            c.releaseOutputBuffer(index, false)
            if (eos) (if (isVideo) videoDone else audioDone).countDown()
        } catch (e: Exception) { fail(e) }
    }

    private fun counted(isVideo: Boolean, size: Int) {
        if (isVideo) videoSamples++ else audioSamples++
        bytes += size
    }

    private fun formatReady(isVideo: Boolean, format: MediaFormat) {
        try {
            if (isVideo) videoTrack = muxer.addTrack(format) else audioTrack = muxer.addTrack(format)
            if (videoTrack >= 0 && (audio == null || audioTrack >= 0) && !muxing) {
                muxer.start(); muxing = true
                // The first video sample in the file is a keyframe: earlier non-key video is dropped.
                var keySeen = false
                for ((v, bytes, info) in early) {
                    if (v && !keySeen) { if (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME == 0) continue; keySeen = true }
                    muxer.writeSampleData(if (v) videoTrack else audioTrack, java.nio.ByteBuffer.wrap(bytes), info)
                    counted(v, bytes.size)
                }
                early.clear()
            }
        } catch (e: Exception) { fail(e) }
    }

    private inner class VideoCallback : MediaCodec.Callback() {
        override fun onInputBufferAvailable(c: MediaCodec, index: Int) {
            if (accepting) freeVideo.add(index) else endVideo(index)
        }
        override fun onOutputBufferAvailable(c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) = write(true, c, index, info)
        override fun onError(c: MediaCodec, e: MediaCodec.CodecException) = fail(e)
        override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) = formatReady(true, format)
    }

    private inner class AudioCallback : MediaCodec.Callback() {
        override fun onInputBufferAvailable(c: MediaCodec, index: Int) {
            if (accepting) { freeAudio.addLast(index); feedAudio() } else endAudio(index)
        }
        override fun onOutputBufferAvailable(c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) = write(false, c, index, info)
        override fun onError(c: MediaCodec, e: MediaCodec.CodecException) = fail(e)
        override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) = formatReady(false, format)
    }

    private var videoEnded = false
    private var audioEnded = false
    private fun endVideo(index: Int) {
        if (videoEnded) return
        videoEnded = true
        runCatching { video.queueInputBuffer(index, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM) }.onFailure { videoDone.countDown() }
    }
    private fun endAudio(index: Int) {
        val a = audio ?: return
        if (audioEnded) return
        audioEnded = true
        runCatching { a.queueInputBuffer(index, 0, 0, maxOf(0, lastAudioUs + 1), MediaCodec.BUFFER_FLAG_END_OF_STREAM) }.onFailure { audioDone.countDown() }
    }

    /**
     * Ends the take: no more input, end-of-stream into both encoders, wait for them to drain (bounded), close the
     * muxer. Returns true when the file was closed cleanly (moov written) with at least one video sample. Blocking:
     * call off the rig and camera threads.
     */
    fun finish(timeoutMs: Long = 3_000): Boolean {
        accepting = false
        handler.post {
            freeVideo.poll()?.let { endVideo(it) }
            freeAudio.removeFirstOrNull()?.let { endAudio(it) }
        }
        val drained = videoDone.await(timeoutMs, TimeUnit.MILLISECONDS) and audioDone.await(timeoutMs, TimeUnit.MILLISECONDS)
        val closed = CountDownLatch(1)
        var ok = false
        handler.post {
            runCatching { video.stop() }; runCatching { video.release() }
            runCatching { audio?.stop() }; runCatching { audio?.release() }
            ok = muxing && videoSamples > 0 && runCatching { muxer.stop() }.isSuccess
            runCatching { muxer.release() }
            closed.countDown()
        }
        closed.await(timeoutMs, TimeUnit.MILLISECONDS)
        thread.quitSafely()
        return ok && !failed && drained
    }
}
