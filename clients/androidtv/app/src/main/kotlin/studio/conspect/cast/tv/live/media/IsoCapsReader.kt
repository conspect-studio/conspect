package studio.conspect.cast.tv.live.media

import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CameraMetadata
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build

/**
 * Fills [CameraCaps] and [EncoderCaps] on the device (lead, #1070 GL outline (c)). Not wired into the rig until
 * GlFanOut (d). Any field that cannot be read is left out, so the camera or encoder is not offered for the ISO.
 */
internal fun readCameraCaps(m: CameraManager, id: String): CameraCaps? = runCatching {
    val c = m.getCameraCharacteristics(id)
    val map = c[CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP] ?: return null
    val sizes = map.getOutputSizes(SurfaceTexture::class.java).orEmpty()
        .associate { (it.width to it.height) to map.getOutputMinFrameDuration(SurfaceTexture::class.java, it) }
    CameraCaps(
        id, c[CameraCharacteristics.LENS_FACING] == CameraMetadata.LENS_FACING_FRONT, sizes,
        c[CameraCharacteristics.SENSOR_INFO_TIMESTAMP_SOURCE] == CameraMetadata.SENSOR_INFO_TIMESTAMP_SOURCE_REALTIME,
    )
}.getOrNull()

/** The best hardware encoder of each type. Performance points are read on API 29+ only; before that, 0 (unknown). */
internal fun readEncoderCaps(): List<EncoderCaps> = listOf(true, false).mapNotNull { hevc ->
    val mime = if (hevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
    runCatching {
        MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            .filter { it.isEncoder && it.supportedTypes.any { t -> t.equals(mime, true) } }
            .filter { if (Build.VERSION.SDK_INT >= 29) it.isHardwareAccelerated else !it.name.startsWith("OMX.google.") && !it.name.startsWith("c2.android.") }
            .mapNotNull { info ->
                val caps = info.getCapabilitiesForType(mime)
                val v = caps.videoCapabilities ?: return@mapNotNull null
                EncoderCaps(
                    hevc, caps.maxSupportedInstances,
                    // The largest standard load the published performance points cover (their own numbers are not
                    // public API): 720p, 1080p, 2160p at 30, 60, 120 fps, in 16x16 blocks per second. Rounds down.
                    if (Build.VERSION.SDK_INT >= 29) {
                        val points = v.supportedPerformancePoints.orEmpty()
                        STANDARD_LOADS.filter { (w, h, fps) ->
                            points.any { it.covers(android.media.MediaCodecInfo.VideoCapabilities.PerformancePoint(w, h, fps)) }
                        }.maxOfOrNull { (w, h, fps) -> ((w + 15) / 16).toLong() * ((h + 15) / 16) * fps } ?: 0L
                    } else 0L,
                    v.supportedWidths.upper, v.supportedHeights.upper, v.bitrateRange.upper,
                )
            }.maxByOrNull { it.maxMacroblocksPerSecond }
    }.getOrNull()
}

private val STANDARD_LOADS = listOf(1280 to 720, 1920 to 1080, 3840 to 2160).flatMap { (w, h) -> listOf(30, 60, 120).map { Triple(w, h, it) } }
