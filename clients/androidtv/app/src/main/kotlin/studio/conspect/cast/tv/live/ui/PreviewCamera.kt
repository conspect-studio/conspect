package studio.conspect.cast.tv.live.ui

import android.Manifest.permission.CAMERA
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.os.Handler
import android.os.HandlerThread
import studio.conspect.cast.tv.iso.camera.cameraGate
import studio.conspect.cast.tv.live.service.LivePreview
import studio.conspect.cast.tv.live.service.SourceFailure

/**
 * The real camera picture BEFORE Go live (lead, design gate 2: never an empty panel). Opens the back camera onto the
 * screen's preview surface only, holding the shared camera gate, so it never fights the ISO; once the live camera owns
 * the device (LivePreview.liveCameraOpen) or the gate is taken, it closes and the live camera's own second target
 * shows the picture. Any failure is kept as [problem] in plain words ("Camera in use by another app").
 */
internal class PreviewCamera(private val context: Context, private val changed: () -> Unit) {
    private val token = Any()
    private var thread: HandlerThread? = null
    private var device: CameraDevice? = null
    private var holding = false
    @Volatile var problem: String? = null
        private set
    /** The camera the screen chose (Switch before live); null: the back camera. Applies at the next [attach]. */
    var cameraId: String? = null

    private val onPreview: () -> Unit = { if (LivePreview.liveCameraOpen) detach() }

    @SuppressLint("MissingPermission") // checked just below
    fun attach() {
        if (device != null || thread != null || LivePreview.liveCameraOpen) return
        val surface = LivePreview.surface?.takeIf { it.isValid } ?: return
        if (context.checkSelfPermission(CAMERA) != PERMISSION_GRANTED) { fail("Camera permission off"); return }
        val m = context.getSystemService(CameraManager::class.java) ?: return
        val cams = studio.conspect.cast.tv.live.service.cameraList(m)
        val id = cameraId?.takeIf { c -> cams.any { it.id == c } } ?: studio.conspect.cast.tv.live.service.CameraChoice.initial(cams)
            ?: run { fail("No camera on this device"); return }
        if (!cameraGate.acquire(token)) { fail("Camera in use by the ISO recording"); return }
        holding = true
        LivePreview.listen(onPreview)
        val t = HandlerThread("live-preview-camera").apply { start() }; thread = t
        // Fault boundary: a throw on the preview camera thread is "Camera could not start", never the process.
        val h: Handler = studio.conspect.cast.tv.live.media.GuardedHandler(t.looper, "preview-camera") { fail("Camera could not start") }
        try {
            m.openCamera(id, object : CameraDevice.StateCallback() {
                override fun onOpened(d: CameraDevice) {
                    device = d
                    @Suppress("DEPRECATION")
                    runCatching { d.createCaptureSession(listOf(surface), object : CameraCaptureSession.StateCallback() {
                        override fun onConfigured(s: CameraCaptureSession) {
                            runCatching {
                                val r = d.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW).apply { addTarget(surface) }.build()
                                s.setRepeatingRequest(r, null, h)
                                ok()
                            }.onFailure { fail(SourceFailure.camera(it as? Exception ?: IllegalStateException())) }
                        }
                        override fun onConfigureFailed(s: CameraCaptureSession) = fail("Camera could not start")
                    }, h) }.onFailure { fail("Camera could not start") }
                }
                override fun onDisconnected(d: CameraDevice) { d.close(); device = null; fail("Camera taken by another app") }
                override fun onError(d: CameraDevice, error: Int) { d.close(); device = null; fail(SourceFailure.camera(IllegalStateException("camera error $error"))) }
            }, h)
        } catch (e: Exception) { fail(SourceFailure.camera(e)); detach() }
    }

    fun detach() {
        LivePreview.unlisten(onPreview)
        runCatching { device?.close() }; device = null
        thread?.quitSafely(); thread = null
        if (holding) { cameraGate.release(token); holding = false }
    }

    private fun ok() { if (problem != null) { problem = null }; changed() }
    private fun fail(why: String) { problem = why; changed() }
}
