package studio.conspect.cast.tv.iso

import android.graphics.ImageFormat
import android.graphics.Rect
import android.media.Image
import android.media.MediaCodec
import android.media.MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible
import android.media.MediaFormat
import studio.conspect.cast.tv.iso.camera.copyPlane

/** Synthetic AVD capacity probe, not a negotiated sender. Decode locally, never transmit. */
internal class SecondaryAvcProof : AutoCloseable {
    private val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
    private val info = MediaCodec.BufferInfo()
    private var originNs: Long? = null
    private var previousUs = -1L
    private var key = false
    private var decoder: MediaCodec? = null
    private val decodedInfo = MediaCodec.BufferInfo()
    // This probe disables B-frames. Check the emitted prefix against actual camera
    // submissions, not just the decoder against whatever the encoder returned.
    // A stopped consumer may abandon buffered tail frames; never drain to transmit.
    private val awaitingEncode = java.util.ArrayDeque<Long>()
    private val pending = java.util.ArrayDeque<Long>()
    private var firstDecoded = -1L
    @Volatile var decodedSpanUs = 0L
        private set
    @Volatile var decodedFrames = 0
        private set
    @Volatile var submittedFrames = 0
        private set
    @Volatile var frames = 0
        private set

    fun start() {
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, 1280, 720).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, COLOR_FormatYUV420Flexible)
            setInteger(MediaFormat.KEY_BIT_RATE, 2_000_000)
            setInteger(MediaFormat.KEY_FRAME_RATE, 30)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
            setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
        }
        codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        codec.start()
    }

    // Consumer thread only. Encoder input and output never wait; the camera drain stays independent.
    fun offer(image: Image, active: () -> Boolean) {
        drain(active)
        val index = codec.dequeueInputBuffer(0)
        if (index < 0) return
        val target = checkNotNull(codec.getInputImage(index))
        for (frame in listOf(image, target)) {
            check(frame.format == ImageFormat.YUV_420_888 && frame.cropRect == Rect(0, 0, 1280, 720))
        }
        val input = image.planes
        val output = target.planes
        for (i in 0..2) {
            val src = input[i]
            val dst = output[i]
            val divisor = if (i == 0) 1 else 2
            copyPlane(src.buffer, src.rowStride, src.pixelStride, dst.buffer, dst.rowStride, dst.pixelStride,
                1280 / divisor, 720 / divisor)
        }
        val first = originNs ?: image.timestamp.also { originNs = it }
        val pts = (image.timestamp - first) / 1000
        // If stopped, release the held input with the codec at shutdown, never enqueue it.
        if (active()) {
            check(awaitingEncode.size < 32)
            // Publish before queueing so a concurrent snapshot includes any in-flight submission.
            submittedFrames++
            codec.queueInputBuffer(index, 0, 1280 * 720 * 3 / 2, pts, 0)
            awaitingEncode.addLast(pts)
        }
        drain(active)
    }

    private fun drain(active: () -> Boolean) {
        decoder?.let(::receive)
        repeat(16) {
            val index = codec.dequeueOutputBuffer(info, 0)
            if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                val format = codec.outputFormat
                check(format.getString(MediaFormat.KEY_MIME) == MediaFormat.MIMETYPE_VIDEO_AVC && decoder == null)
                format.setInteger(MediaFormat.KEY_COLOR_FORMAT, COLOR_FormatYUV420Flexible)
                val receiver = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
                decoder = receiver
                receiver.configure(format, null, null, 0)
                receiver.start()
                return@repeat
            }
            if (index < 0) return
            try {
                if (info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) {
                    val bytes = checkNotNull(codec.getOutputBuffer(index))
                    check(bytes.remaining() == info.size)
                    if (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0) key = true
                    check(key && info.presentationTimeUs > previousUs)
                    check(info.presentationTimeUs == awaitingEncode.removeFirst())
                    previousUs = info.presentationTimeUs
                    frames++
                    if (!active()) return
                    val receiver = checkNotNull(decoder)
                    receive(receiver)
                    // Do not queue unbounded data or drop reference frames to make the proof pass.
                    check(pending.size < 32)
                    // Allow bounded decoder startup on the test consumer, never on the camera drain.
                    val slot = receiver.dequeueInputBuffer(100_000)
                    check(slot >= 0)
                    checkNotNull(receiver.getInputBuffer(slot)).put(bytes)
                    if (!active()) return
                    receiver.queueInputBuffer(slot, 0, info.size, previousUs, 0)
                    pending.addLast(previousUs)
                    receive(receiver)
                }
            } finally {
                codec.releaseOutputBuffer(index, false)
            }
        }
    }

    private fun receive(receiver: MediaCodec) {
        repeat(16) {
            val index = receiver.dequeueOutputBuffer(decodedInfo, 0)
            if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) return@repeat
            if (index < 0) return
            try {
                if (decodedInfo.size == 0) return@repeat
                val pts = decodedInfo.presentationTimeUs
                check(pts == pending.removeFirst()) // no B-frames in this local probe
                checkNotNull(receiver.getOutputImage(index)).use { picture ->
                    val crop = picture.cropRect
                    check(crop.width() == 1280 && crop.height() == 720)
                    val y = picture.planes.first()
                    val data = y.buffer
                    check((1..7).any { row -> (1..7).any { col ->
                        val at = (crop.top + row * 90) * y.rowStride + (crop.left + col * 160) * y.pixelStride
                        (data.get(data.position() + at).toInt() and 255) > 32
                    } })
                }
                if (firstDecoded < 0) firstDecoded = pts
                decodedSpanUs = pts - firstDecoded
                check(decodedFrames < submittedFrames)
                decodedFrames++
            } finally {
                receiver.releaseOutputBuffer(index, false)
            }
        }
    }

    override fun close() {
        try { decoder?.release() } finally { codec.release() }
    }
}
