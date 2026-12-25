package studio.conspect.cast.tv.live.service

import android.content.Context
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.moq.MoqTls
import studio.conspect.cast.tv.live.session.EnginePublishLeases
import studio.conspect.cast.tv.live.session.HttpsEngineHttp

/**
 * What the connected flow hands the live service for one broadcast: where to publish and with which session
 * credential. Never persisted, never logged ([toString] names nothing); after a process kill the user signs the
 * resume in again through the connected flow, which sets a fresh destination.
 */
internal class LiveDestination(
    val engineBaseUrl: String,
    val sourceId: String,
    val sessionToken: () -> String,
    val tls: MoqTls = MoqTls(),
) {
    init { require(engineBaseUrl.startsWith("https://")) }
    override fun toString() = "LiveDestination(<redacted>)"
}

/**
 * The real rig: phone camera (back camera, else the first) and microphone into the encoders and a MoQ publisher
 * against the engine's publish leases. 1280x720 at 30 fps, 2.5 Mbit/s; the device governor and encoder load step it
 * down. Installed by the connected flow through [LiveService.rigFactory].
 */
internal object ConnectedRig {
    val DEFAULT = LiveVideoConfig(1280, 720, 30, 2_500_000)

    fun factory(destination: LiveDestination, cfg: LiveVideoConfig = DEFAULT):
        (Context, LiveIntent, () -> Unit) -> MediaRig = { context, intent, changed ->
        val leases = EnginePublishLeases(HttpsEngineHttp(null), destination.engineBaseUrl, destination.sourceId,
            destination.sessionToken, System::currentTimeMillis)
        val camera = if (intent.camera) backCamera(context)?.let { CameraVideoSource(context, it) } else null
        val mic = if (intent.mic) MicAudioSource(context) else null
        LiveRig(camera, mic, cfg, { v, a, asc, key, onView ->
            MoqPublisher(leases, destination.tls, wantVideo = v, wantAudio = a, videoHint = cfg.width to cfg.height,
                audioConfig = asc, quality = null, requestKeyframe = key, applyQuality = {}, onView = onView)
        }, changed)
    }

    private fun backCamera(context: Context): String? = runCatching {
        val m = context.getSystemService(CameraManager::class.java)
        m.cameraIdList.firstOrNull { m.getCameraCharacteristics(it)[CameraCharacteristics.LENS_FACING] == CameraCharacteristics.LENS_FACING_BACK }
            ?: m.cameraIdList.firstOrNull()
    }.getOrNull()
}
