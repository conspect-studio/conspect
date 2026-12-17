package studio.conspect.cast.tv.iso.camera

import android.Manifest.permission.CAMERA
import android.Manifest.permission.RECORD_AUDIO
import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.content.Context
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.media.MediaRecorder
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.util.Range
import android.util.Size
import android.view.Surface
import java.io.File
import java.util.concurrent.atomic.AtomicReference

/**
 * One foreground-only, record-only take. Caller reserves an exclusive empty private MP4 and
 * owns validation, recovery and retention (including cancellation). Callbacks run on main.
 * Supply a thread-safe foreground flag for the consenting activity, not process visibility.
 * Signal foregroundLost immediately on pause/lock/PiP; periodic checks are a backstop only.
 */
class LocalIsoRecorder private constructor(
    private val context: Context,
    private val cameraId: String,
    private val output: File,
    private val isForeground: () -> Boolean,
    private val microphone: Boolean,
    onStarted: () -> Unit,
    onFinished: (IsoResult) -> Unit,
) {
    companion object {
        /** Invoke only from an explicit local Record action after the app's consent flow. */
        fun startFromLocalAction(
            context: Context,
            cameraId: String,
            output: File,
            isForeground: () -> Boolean,
            microphone: Boolean = false,
            onStarted: () -> Unit = {},
            onFinished: (IsoResult) -> Unit,
        ): LocalIsoRecorder = LocalIsoRecorder(
            context.applicationContext, cameraId, output, isForeground, microphone, onStarted, onFinished,
        ).apply {
            // Do not redeem a background or denied action if access changes before dispatch.
            val initial = denied()
            worker.post {
                if (initial != null) take.end(initial) else {
                    worker.postDelayed(watch, 250)
                    take.begin()
                }
            }
        }
    }

    private val thread = HandlerThread("local-iso").apply { start() }
    private val worker = Handler(thread.looper)
    private val main = Handler(Looper.getMainLooper())
    private val requested = AtomicReference<IsoReason?>(null)
    private val take = IsoTake(
        PlatformCapture(), ::denied,
        started = { main.post { if (requested.get() == null) onStarted() } },
        finished = { reason, finalized ->
            requested.compareAndSet(null, reason)
            thread.quitSafely()
            main.post { onFinished(IsoResult(output, reason, finalized)) }
        },
    )
    private val watch = object : Runnable {
        override fun run() {
            take.checkAccess()
            if (requested.get() == null) worker.postDelayed(this, 250)
        }
    }

    fun stop() = request(IsoReason.STOPPED)
    fun cancel() = request(IsoReason.CANCELLED)
    fun foregroundLost() = request(IsoReason.FOREGROUND_LOST)
    fun permissionsChanged() { denied()?.let(::request) }

    private fun request(reason: IsoReason) {
        if (requested.compareAndSet(null, reason)) worker.post { take.end(reason) }
    }

    private fun denied(): IsoReason? = requested.get() ?: try {
        blocked(
            isForeground() && context.getSystemService(PowerManager::class.java)?.isInteractive == true &&
                context.getSystemService(KeyguardManager::class.java)?.isKeyguardLocked == false,
            context.checkSelfPermission(CAMERA) == PERMISSION_GRANTED,
            microphone,
            microphone && context.checkSelfPermission(RECORD_AUDIO) == PERMISSION_GRANTED,
        )
    } catch (_: Exception) {
        IsoReason.ERROR
    }

    private inner class PlatformCapture : Capture {
        private lateinit var device: CameraDevice
        private var session: CameraCaptureSession? = null
        private var recorder: MediaRecorder? = null
        private var surface: Surface? = null
        private var orientation = 0
        private val size = Size(1280, 720)
        private val fps = Range(30, 30)

        private val cameraCallback = object : CameraDevice.StateCallback() {
            override fun onOpened(camera: CameraDevice) {
                device = camera
                take.opened()
            }
            override fun onDisconnected(camera: CameraDevice) {
                device = camera
                take.opened(failed = true)
            }
            override fun onError(camera: CameraDevice, error: Int) = onDisconnected(camera)
            override fun onClosed(camera: CameraDevice) = take.closed()
        }

        private val sessionCallback = object : CameraCaptureSession.StateCallback() {
            override fun onConfigured(value: CameraCaptureSession) {
                if (recorder == null) {
                    value.close()
                    return
                }
                session = value
                take.configured()
            }
            override fun onConfigureFailed(value: CameraCaptureSession) = take.end(IsoReason.ERROR)
            override fun onClosed(value: CameraCaptureSession) {
                if (session === value) take.end(IsoReason.ERROR)
            }
        }

        // The guard checks current runtime grants again immediately before every sensor operation.
        @SuppressLint("MissingPermission")
        override fun open() {
            val path = output.canonicalFile
            require(path.extension == "mp4" && path.isFile && path.length() == 0L)
            require(listOf(context.noBackupFilesDir, context.filesDir).any {
                path.path.startsWith(it.canonicalPath + File.separator)
            })
            val manager = checkNotNull(context.getSystemService(CameraManager::class.java))
            val info = manager.getCameraCharacteristics(cameraId)
            val map = checkNotNull(info[CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP])
            require(map.getOutputSizes(MediaRecorder::class.java)?.contains(size) == true)
            require(info[CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES]?.contains(fps) == true)
            orientation = checkNotNull(info[CameraCharacteristics.SENSOR_ORIENTATION])
            check(denied() == null)
            manager.openCamera(cameraId, cameraCallback, worker)
        }

        @Suppress("DEPRECATION") // Camera2 list/Handler and MediaRecorder() for API 23.
        override fun configure() {
            val media = if (Build.VERSION.SDK_INT >= 31) MediaRecorder(context) else MediaRecorder()
            recorder = media
            media.setOnErrorListener { _, _, _ -> request(IsoReason.ERROR) }
            media.setOnInfoListener { _, what, _ ->
                if (what == MediaRecorder.MEDIA_RECORDER_INFO_MAX_FILESIZE_REACHED ||
                    what == MediaRecorder.MEDIA_RECORDER_INFO_MAX_DURATION_REACHED
                ) request(IsoReason.ERROR)
            }
            if (microphone) media.setAudioSource(MediaRecorder.AudioSource.MIC)
            media.setVideoSource(MediaRecorder.VideoSource.SURFACE)
            media.setOutputFormat(MediaRecorder.OutputFormat.MPEG_4)
            media.setVideoEncoder(MediaRecorder.VideoEncoder.H264)
            media.setVideoSize(size.width, size.height)
            media.setVideoFrameRate(fps.upper)
            media.setVideoEncodingBitRate(5_000_000)
            media.setOrientationHint(orientation)
            if (microphone) {
                media.setAudioEncoder(MediaRecorder.AudioEncoder.AAC)
                media.setAudioSamplingRate(48_000)
                media.setAudioEncodingBitRate(128_000)
            }
            // No create/truncate flags: a lost reservation must not silently become a new file.
            ParcelFileDescriptor.open(output, ParcelFileDescriptor.MODE_READ_WRITE).use {
                check(it.statSize == 0L)
                media.setOutputFile(it.fileDescriptor)
                check(denied() == null)
                media.prepare()
            }
            val target = media.surface
            surface = target
            check(denied() == null)
            device.createCaptureSession(listOf(target), sessionCallback, worker)
        }

        override fun start() {
            val request = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD).apply {
                addTarget(checkNotNull(surface))
                set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, fps)
            }.build()
            check(denied() == null)
            checkNotNull(session).setRepeatingRequest(request, null, worker)
            check(denied() == null)
            checkNotNull(recorder).start()
        }

        override fun stop() {
            try {
                session?.stopRepeating()
            } finally {
                checkNotNull(recorder).stop()
            }
        }

        override fun release() {
            val media = recorder
            recorder = null
            try {
                session?.close()
            } finally {
                try {
                    media?.release()
                } finally {
                    surface?.release()
                }
            }
        }

        override fun closeCamera() = device.close()
    }
}
