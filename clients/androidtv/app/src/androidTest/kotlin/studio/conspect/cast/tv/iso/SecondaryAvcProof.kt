package studio.conspect.cast.tv.iso

import android.graphics.ImageFormat
import android.graphics.Rect
import android.media.Image
import android.media.MediaCodec
import android.media.MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible
import android.media.MediaFormat
import studio.conspect.cast.tv.iso.camera.copyPlane

/** Synthetic AVD capacity probe, not a negotiated sender. Discard every encoded buffer. */
internal class SecondaryAvcProof : AutoCloseable {
    private val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
    private val info = MediaCodec.BufferInfo()
    private var originNs: Long? = null
    private var previousUs = -1L
    private var key = false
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

    // Consumer thread only. No waits for input or output; the camera drain stays independent.
    fun offer(image: Image, active: () -> Boolean) {
        drain()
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
        // If stopped, release the held input with the codec at shutdown, never enqueue it.
        if (active()) codec.queueInputBuffer(index, 0, 1280 * 720 * 3 / 2, (image.timestamp - first) / 1000, 0)
        drain()
    }

    private fun drain() {
        repeat(16) {
            val index = codec.dequeueOutputBuffer(info, 0)
            if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                check(codec.outputFormat.getString(MediaFormat.KEY_MIME) == MediaFormat.MIMETYPE_VIDEO_AVC)
                return@repeat
            }
            if (index < 0) return
            try {
                if (info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) {
                    check(checkNotNull(codec.getOutputBuffer(index)).remaining() >= info.size)
                    if (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0) key = true
                    check(key && info.presentationTimeUs > previousUs)
                    previousUs = info.presentationTimeUs
                    frames++
                }
            } finally {
                codec.releaseOutputBuffer(index, false)
            }
        }
    }

    override fun close() = codec.release()
}
