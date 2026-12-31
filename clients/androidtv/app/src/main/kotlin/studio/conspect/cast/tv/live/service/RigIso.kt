package studio.conspect.cast.tv.live.service

import android.content.Context
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.media.Image
import android.os.Handler
import android.os.Looper
import studio.conspect.cast.tv.iso.IsoController
import studio.conspect.cast.tv.iso.camera.recordingRotation
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.media.RigIsoRecorder
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * The live rig's ISO takes (#1070 (b)) in the app's one ISO library: reserved and published through
 * [IsoController] (its single disk worker and store, the same validator as standalone takes), recorded by
 * [RigIsoRecorder]. The file is private to the app, like every ISO take; nothing of it is sent.
 */
internal class RigIso(private val context: Context, private val cameraOf: () -> String) : LiveRig.IsoTakeFactory {
    constructor(context: Context, cameraId: String) : this(context, { cameraId })
    private val main = Handler(Looper.getMainLooper())

    override fun open(microphone: Boolean, cfg: LiveVideoConfig, stamp: (Long) -> Long?, ready: (LiveRig.IsoTake?) -> Unit,
                      failed: (String) -> Unit) {
        main.post {
            val controller = IsoController.get(context)
            controller.reserveForRig(microphone) { reserved ->
                val r = reserved.getOrElse { failed(if (it is java.io.IOException) "Not enough free space for the ISO" else "ISO could not start"); return@reserveForRig }
                val fault = IsoRecorderFault()
                val recorder = runCatching {
                    RigIsoRecorder(r.file, cfg.width, cfg.height, cfg.fps, microphone, rotation(), stamp,
                        onError = { e ->
                            android.util.Log.w("RigIso", "ISO encoder fault: ${e.javaClass.simpleName}")
                            fault.report()
                        })
                }.getOrElse {
                    // Nothing written: publish turns the empty reservation into an incomplete entry, never a clip.
                    controller.publishForRig(r.id, clean = false) {}
                    failed("ISO could not start"); return@reserveForRig
                }
                ready(Take(controller, r.id, recorder, fault))
            }
        }
    }

    /** Clockwise hint for an unmirrored file: the camera's sensor orientation for the display's rotation now. */
    private fun rotation(): Int = runCatching {
        val info = context.getSystemService(CameraManager::class.java).getCameraCharacteristics(cameraOf())
        val sensor = info[CameraCharacteristics.SENSOR_ORIENTATION] ?: 0
        val front = info[CameraCharacteristics.LENS_FACING] == CameraCharacteristics.LENS_FACING_FRONT
        @Suppress("DEPRECATION")
        val display = (context.getSystemService(Context.WINDOW_SERVICE) as android.view.WindowManager).defaultDisplay.rotation
        recordingRotation(sensor, display, front)
    }.getOrDefault(0)

    private inner class Take(private val controller: IsoController, private val id: String, private val rec: RigIsoRecorder,
                             private val fault: IsoRecorderFault) : LiveRig.IsoTake {
        override fun frame(image: Image) { rec.offerImage(image) }
        override fun frameFilled(ns: Long, waitMs: Long, fill: (Array<Image.Plane>) -> Unit) { rec.offerFilled(ns, waitMs, fill) }
        override fun pcm(block: ShortArray, us: Long) = rec.pushPcm(block, us)
        override val framesDropped: Long get() = rec.framesDropped
        override val bytes: Long get() = rec.bytes
        override val fileBytes: Long get() = rec.fileBytes
        override val storageFreeBytes: Long get() = rec.storageFreeBytes
        override val written: Long get() = rec.written
        override val fragments: Int get() = rec.fragments
        override var onFault: (() -> Unit)?
            get() = fault.listener
            set(value) { fault.listener = value }
        override fun flushPressure() = rec.flushPressure()
        override val stats: String get() = "in:${rec.framesIn};dropped:${rec.framesDropped};video_out:${rec.videoSamples};" +
            "audio_out:${rec.audioSamples};file_drops:${rec.fileDrops};pcm_in:${rec.pcmIn};pcm_dropped:${rec.pcmDropped};" +
            "pcm_gap_max_ms:${rec.pcmGapMaxUs / 1000};aac_dropped:${rec.aacDropped}"
        override val soundLost: Boolean get() = rec.soundLost
        override fun close(status: studio.conspect.cast.tv.iso.store.IsoClipStore.Status) {
            val ok = rec.finish()
            // Lead (run 9e82f26c): a dropped sound block is reported in the take's status, never only counted. The
            // take is kept, published as incomplete (INTERRUPTED: "parts may be missing"), like a standalone take
            // without mic coverage.
            if (rec.pcmDropped > 0) android.util.Log.w("RigIso", "ISO sound blocks dropped=${rec.pcmDropped} of ${rec.pcmIn}")
            if (rec.aacDropped > 0) android.util.Log.w("RigIso", "ISO startup AAC samples dropped=${rec.aacDropped}")
            val done = CountDownLatch(1)
            val publishStatus = when {
                // Lost encoded pictures can break dependent frames until the next keyframe. Unlike input
                // frame pacing, this leaves a hole in the encoded stream even if the file closes cleanly.
                !ok || !rec.startupComplete || rec.soundLost -> studio.conspect.cast.tv.iso.store.IsoClipStore.Status.INTERRUPTED
                else -> status
            }
            main.post { controller.publishForRig(id, publishStatus) { done.countDown() } }
            done.await(10, TimeUnit.SECONDS)
        }
    }
}
