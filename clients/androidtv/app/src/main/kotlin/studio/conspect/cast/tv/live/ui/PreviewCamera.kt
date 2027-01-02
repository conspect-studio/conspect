package studio.conspect.cast.tv.live.ui

import android.Manifest.permission.CAMERA
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.os.Handler
import android.os.HandlerThread
import studio.conspect.cast.tv.iso.camera.cameraGate
import studio.conspect.cast.tv.live.service.LivePreview
import studio.conspect.cast.tv.live.service.SourceFailure

/** Camera preview before Go live; each open owns its callback generation and shared camera gate. */
internal class PreviewCamera(private val context: Context, private val changed: () -> Unit) {
    private val lock = Any()
    private val opens = PreviewOpenGeneration()
    private val reattach = PreviewReattach()
    private val callbackHandler = Handler(android.os.Looper.getMainLooper())
    private var thread: HandlerThread? = null
    private var device: CameraDevice? = null
    @Volatile private var attached = false
    @Volatile var problem: String? = null
        private set
    var cameraId: String? = null

    private val onPreview: () -> Unit = { if (LivePreview.liveCameraOpen) detach() }

    @SuppressLint("MissingPermission")
    fun attach() {
        synchronized(lock) {
            if (attached || LivePreview.liveCameraOpen || reattach.deferIfOwned()) return
        }
        val surface = LivePreview.surface?.takeIf { it.isValid } ?: return
        if (context.checkSelfPermission(CAMERA) != PERMISSION_GRANTED) { fail("Camera permission off"); return }
        val manager = context.getSystemService(CameraManager::class.java) ?: return
        val cameras = studio.conspect.cast.tv.live.service.cameraList(manager)
        val id = cameraId?.takeIf { wanted -> cameras.any { it.id == wanted } }
            ?: studio.conspect.cast.tv.live.service.CameraChoice.initial(cameras)
            ?: run { fail("No camera on this device"); return }

        val token = Any()
        val generation = synchronized(lock) {
            if (attached || LivePreview.liveCameraOpen) return
            if (reattach.deferIfOwned()) return
            if (!cameraGate.acquire(token)) { fail("Camera in use by the ISO recording"); return }
            val next = opens.attach { releaseGate(token) } ?: run {
                cameraGate.release(token)
                return
            }
            reattach.acquired()
            attached = true
            activeGeneration = next
            next
        }
        try {
            val worker = HandlerThread("live-preview-camera").apply { start() }
            synchronized(lock) {
                if (!opens.isCurrent(generation)) { worker.quitSafely(); opens.resolved(generation)?.invoke(); return }
                attached = true
                thread = worker
            }
            LivePreview.listen(onPreview)
            val handler: Handler = studio.conspect.cast.tv.live.media.GuardedHandler(worker.looper, "preview-camera") {
                failIfCurrent(generation, "Camera could not start")
            }
        manager.openCamera(id, object : CameraDevice.StateCallback() {
                override fun onOpened(opened: CameraDevice) {
                    val detachedRelease = opens.resolved(generation)
                    val current = synchronized(lock) {
                        if (!attached || !opens.isCurrent(generation)) false else { device = opened; true }
                    }
                    if (!current) {
                        opened.close()
                        detachedRelease?.invoke()
                        return
                    }
                    detachedRelease?.invoke()
                    @Suppress("DEPRECATION")
                    runCatching {
                        opened.createCaptureSession(listOf(surface), object : CameraCaptureSession.StateCallback() {
                            override fun onConfigured(session: CameraCaptureSession) {
                                if (!isCurrentDevice(generation, opened)) { session.close(); return }
                                runCatching {
                                    val request = opened.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW)
                                        .apply { addTarget(surface) }.build()
                                    session.setRepeatingRequest(request, null, handler)
                                    ok()
                                }.onFailure { failIfCurrent(generation, SourceFailure.camera(it as? Exception ?: IllegalStateException())) }
                            }

                            override fun onConfigureFailed(session: CameraCaptureSession) {
                                session.close()
                                failIfCurrent(generation, "Camera could not start")
                            }
                        }, handler)
                    }.onFailure { failIfCurrent(generation, "Camera could not start") }
                }

                override fun onDisconnected(disconnected: CameraDevice) {
                    val detachedRelease = opens.resolved(generation)
                    disconnected.close()
                    detachedRelease?.invoke()
                    if (opens.isCurrent(generation)) {
                        failIfCurrent(generation, "Camera taken by another app")
                        detachGeneration(generation)
                    }
                }

                override fun onError(failed: CameraDevice, error: Int) {
                    val detachedRelease = opens.resolved(generation)
                    failed.close()
                    detachedRelease?.invoke()
                    if (opens.isCurrent(generation)) {
                        failIfCurrent(generation, SourceFailure.camera(IllegalStateException("camera error $error")))
                        detachGeneration(generation)
                    }
                }
            }, callbackHandler)
        } catch (error: Exception) {
            opens.resolved(generation)?.invoke()
            failIfCurrent(generation, error)
            detachGeneration(generation)
        }
    }

    fun detach() {
        val resources = synchronized(lock) {
            reattach.cancel()
            if (!attached) {
                opens.detach(activeGeneration)
                null
            } else {
                val oldThread = thread
                val oldDevice = device
                attached = false
                thread = null
                device = null
                val release = opens.detach(activeGeneration)
                Triple(oldDevice, oldThread, release)
            }
        }
        resources?.let(::closeResources)
        LivePreview.unlisten(onPreview)
    }

    private fun releaseGate(token: Any) {
        val retry = synchronized(lock) {
            if (!cameraGate.release(token)) return
            reattach.released()
        }
        if (retry) callbackHandler.post {
            // A later pause/surface detach may have cancelled this while the callback was queued.
            if (synchronized(lock) { reattach.takeReady() }) attach()
        }
    }

    private var activeGeneration = 0L

    private fun isCurrentDevice(generation: Long, expected: CameraDevice): Boolean =
        synchronized(lock) { attached && activeGeneration == generation && opens.isCurrent(generation) && device === expected }

    private fun failIfCurrent(generation: Long, message: String) {
        if (synchronized(lock) { attached && activeGeneration == generation && opens.isCurrent(generation) }) fail(message)
    }

    private fun failIfCurrent(generation: Long, error: Exception) {
        if (synchronized(lock) { attached && activeGeneration == generation && opens.isCurrent(generation) }) fail(error)
    }

    private fun detachGeneration(generation: Long) {
        val resources = synchronized(lock) {
            if (!attached || activeGeneration != generation) null else {
                attached = false
                val result = Triple(device.also { device = null }, thread.also { thread = null }, opens.detach(generation))
                result
            }
        }
        if (resources != null) { LivePreview.unlisten(onPreview); closeResources(resources) }
    }

    private fun closeResources(resources: Triple<CameraDevice?, HandlerThread?, (() -> Unit)?>) {
        val (oldDevice, oldThread, release) = resources
        val close = Runnable {
            runCatching { oldDevice?.close() }
            release?.invoke()
            oldThread?.quitSafely()
        }
        if (oldThread != null && Handler(oldThread.looper).post(close)) return
        close.run()
    }

    private fun ok() { if (problem != null) { problem = null }; changed() }
    private fun fail(message: String) { problem = message; changed() }
    private fun fail(error: Exception) = fail(SourceFailure.camera(error))
}
