package studio.conspect.cast.tv.iso.camera

import android.Manifest.permission.CAMERA
import studio.conspect.cast.tv.iso.IsoCapacity
import android.Manifest.permission.RECORD_AUDIO
import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.content.Context
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.params.OutputConfiguration
import android.hardware.camera2.params.SessionConfiguration
import android.media.MediaRecorder
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.os.SystemClock
import android.util.Range
import android.util.Size
import android.view.Surface
import java.io.File
import java.util.concurrent.atomic.AtomicReference

internal fun <T : Any> captureTargets(preview: T?, output: File?, videoOnly: T? = null, prepare: (File) -> T): List<T> {
    if (videoOnly != null) {
        require(preview == null && output == null)
        return listOf(videoOnly)
    }
    return if (output == null) listOf(requireNotNull(preview)) else listOfNotNull(prepare(output), preview)
}

/** Explicit local video-only source. No recorder, file, microphone, transport or auto-restart.
 * Keep draining the caller-owned sink until closure; losing the only sink ends the camera. */
internal class LocalVideoSource private constructor(private val camera: CameraRun) {
    companion object {
        fun startFromLocalAction(
            context: Context, cameraId: String, isForeground: () -> Boolean, sink: LocalLiveVideo,
            onStarted: () -> Unit, onFinished: (IsoReason) -> Unit,
        ): LocalVideoSource {
            sink.claim()
            return LocalVideoSource(CameraRun(context.applicationContext, cameraId, null, isForeground,
                false, null, sink, onStarted) { reason, _, _, _ -> onFinished(reason) }.apply { begin() })
        }
    }

    fun stop() = camera.stop()
    fun foregroundLost() = camera.foregroundLost()
    fun permissionsChanged() = camera.permissionsChanged()
}

/**
 * Explicit foreground preview only. No recording consent, file or audio source. Caller owns
 * the 1280x720 TextureView surface until main-thread onFinished. For handoff, stop and wait
 * for STOPPED before acting on a separate, still-current local Record request.
 */
class LocalIsoPreview private constructor(private val camera: CameraRun) {
    companion object {
        fun startFromLocalAction(
            context: Context,
            cameraId: String,
            preview: Surface,
            isForeground: () -> Boolean,
            onStarted: () -> Unit = {},
            onFinished: (IsoReason) -> Unit,
        ): LocalIsoPreview = LocalIsoPreview(
            CameraRun(context.applicationContext, cameraId, null, isForeground, false, preview, null, onStarted) {
                reason, _, _, _ -> onFinished(reason)
            }.apply { begin() },
        )
    }

    fun stop() = camera.stop()
    fun cancel() = camera.cancel()
    fun foregroundLost() = camera.foregroundLost()
    fun permissionsChanged() = camera.permissionsChanged()
}

/**
 * One foreground-only, record-only take. Caller reserves an exclusive empty private MP4 and
 * owns validation, recovery and retention (including cancellation). Callbacks run on main.
 * Supply a thread-safe foreground flag for the consenting activity, not process visibility.
 * Signal foregroundLost immediately on pause/lock/PiP; periodic checks are a backstop only.
 */
class LocalIsoRecorder private constructor(private val camera: CameraRun) {
    companion object {
        // Preserve the original positional callback signature.
        fun startFromLocalAction(
            context: Context,
            cameraId: String,
            output: File,
            isForeground: () -> Boolean,
            microphone: Boolean,
            onStarted: () -> Unit,
            onFinished: (IsoResult) -> Unit,
        ) = startFromLocalAction(context, cameraId, output, isForeground, microphone, onStarted, null, onFinished)

        /** Invoke only from an explicit local Record action after the app's consent flow. */
        fun startFromLocalAction(
            context: Context,
            cameraId: String,
            output: File,
            isForeground: () -> Boolean,
            microphone: Boolean = false,
            onStarted: () -> Unit = {},
            preview: Surface? = null,
            onFinished: (IsoResult) -> Unit,
        ): LocalIsoRecorder = startForDisplay(context, cameraId, output, isForeground, microphone, onStarted,
            preview, Surface.ROTATION_0, onFinished)

        internal fun startForDisplay(
            context: Context, cameraId: String, output: File, isForeground: () -> Boolean, microphone: Boolean,
            onStarted: () -> Unit, preview: Surface?, displayRotation: Int, onFinished: (IsoResult) -> Unit,
        ): LocalIsoRecorder = LocalIsoRecorder(
            CameraRun(context.applicationContext, cameraId, output, isForeground, microphone, preview, null, onStarted,
                displayRotation = displayRotation) {
                reason, finalized, timing, released -> onFinished(IsoResult(output, reason, finalized, released).apply { clock = timing })
            }.apply { begin() },
        )

        /** Separate opt-in for the same local action. Never attach to an existing take. */
        internal fun startFromLocalAction(
            context: Context,
            cameraId: String,
            output: File,
            isForeground: () -> Boolean,
            live: LocalLiveVideo,
            microphone: Boolean = false,
            onStarted: () -> Unit = {},
            preview: Surface? = null,
            onStartRequested: (() -> Unit)? = null,
            displayRotation: Int = Surface.ROTATION_0,
            onFinished: (IsoResult) -> Unit,
        ): LocalIsoRecorder {
            require(!microphone || onStartRequested == null)
            live.claim()
            return LocalIsoRecorder(
                CameraRun(context.applicationContext, cameraId, output, isForeground, microphone, preview, live, onStarted,
                    onStartRequested, displayRotation) {
                    reason, finalized, timing, released -> onFinished(IsoResult(output, reason, finalized, released).apply { clock = timing })
                }.apply { begin() },
            )
        }
    }

    fun stop() = camera.stop()
    fun cancel() = camera.cancel()
    fun foregroundLost() = camera.foregroundLost()
    fun permissionsChanged() = camera.permissionsChanged()
    // The controller already observed a denial. A new grant cannot revive this take.
    internal fun permissionLost() = camera.permissionLost()
    internal fun latestPeak() = camera.latestPeak()

    /** Only during Both. True accepts one asynchronous stop; callback on main after recorder
     * release. Keep all caller surfaces until the separate whole-session onFinished callback. */
    internal fun stopIsoKeepingLive(onIsoFinished: (IsoResult) -> Unit): Boolean =
        camera.stopIsoKeepingLive(onIsoFinished)
}

/** One owner of the camera at a time: the ISO recorder or the live camera source (#1070). */
internal val cameraGate = CameraGate()

// Camera2 cannot cancel a pending open. Receive device callbacks on a stable looper so even
// a camera delivered after the worker's deadline is closed, never configured. Detaching drops
// the reference to the run (including caller-owned surfaces) even if Camera2 keeps this relay.
private class DeviceRelay(private val worker: Handler) : CameraDevice.StateCallback() {
    @Volatile var receiver: CameraDevice.StateCallback? = null

    private fun dispatch(camera: CameraDevice, event: CameraDevice.StateCallback.() -> Unit) {
        if (!worker.post {
                val current = receiver
                if (current == null) closeLate(camera) else current.event()
            }) closeLate(camera)
    }

    private fun closeLate(camera: CameraDevice) {
        try {
            camera.close()
        } catch (_: Exception) {
            // The camera gate remains quarantined after an unconfirmed close.
        }
    }

    override fun onOpened(camera: CameraDevice) = dispatch(camera) { onOpened(camera) }
    override fun onDisconnected(camera: CameraDevice) = dispatch(camera) { onDisconnected(camera) }
    override fun onError(camera: CameraDevice, error: Int) = dispatch(camera) { onError(camera, error) }
    override fun onClosed(camera: CameraDevice) {
        worker.post { receiver?.onClosed(camera) }
    }
}

private class CameraRun(
    private val context: Context,
    private val cameraId: String,
    private val output: File?,
    private val isForeground: () -> Boolean,
    private val microphone: Boolean,
    private val preview: Surface?,
    private val live: LocalLiveVideo?,
    onStarted: () -> Unit,
    private val onStartRequested: (() -> Unit)? = null,
    private val displayRotation: Int = Surface.ROTATION_0,
    onFinished: (IsoReason, Boolean, SensorClock?, Boolean) -> Unit,
) {
    fun begin() {
        // Do not redeem a background or denied action if access changes before dispatch.
        val initial = denied() ?: if (live?.revoked == true) IsoReason.ERROR else null
        live?.bind { if (output == null) stop() else worker.post { capture.detachLive() } }
        worker.post {
            if (initial != null) take.end(initial) else {
                worker.postDelayed(watch, 250)
                take.begin()
            }
        }
    }

    private val thread = HandlerThread("local-iso").apply { start() }
    private val worker = Handler(thread.looper)
    private val main = Handler(Looper.getMainLooper())
    private val relay = DeviceRelay(worker)
    private val requested = AtomicReference<IsoReason?>(null)
    private val meter = RecorderPeak(microphone && output != null)
    private val samples = SensorSamples()
    fun latestPeak() = if (requested.get() == null) meter.latest(android.os.SystemClock.elapsedRealtime()) else null
    private val capture = PlatformCapture()
    private val isoCallback = AtomicReference<((IsoResult) -> Unit)?>(null)
    private val barrier = IsoFinishBarrier { reason, finalized ->
        reportIso(reason, finalized)
        thread.quitSafely()
        val timing = samples.snapshot
        val released = releaseConfirmed()
        main.post { onFinished(reason, finalized, timing, released) }
    }

    private fun releaseConfirmed(): Boolean = take.releaseConfirmed

    private fun reportIso(reason: IsoReason, finalized: Boolean) {
        val callback = isoCallback.getAndSet(null) ?: return
        val result = IsoResult(checkNotNull(output), reason, finalized, releaseConfirmed()).apply {
            clock = samples.snapshot
        }
        main.post { callback(result) }
    }

    @Synchronized fun stopIsoKeepingLive(callback: (IsoResult) -> Unit): Boolean {
        if (live?.acceptingFrames != true || requested.get() != null || isoRequested) return false
        isoRequested = true
        isoCallback.set(callback)
        return worker.post { capture.stopIsoKeepingLive() }
    }

    @Volatile private var isoRequested = false
    private val take = IsoTake(
        capture, ::denied,
        started = { main.post { if (requested.get() == null) onStarted() } },
        finished = { reason, finalized ->
            meter.stop()
            synchronized(this) { requested.compareAndSet(null, reason) }
            capture.finishLive()
            relay.receiver = null
            barrier.closed(reason, finalized)
        },
        schedule = { delay, task -> worker.postDelayed(task, delay) },
        gate = cameraGate,
    )
    private val watch = object : Runnable {
        override fun run() {
            take.checkAccess()
            if (barrier.requiresMicrophone(microphone)) capture.pollPeak()
            if (live != null && !live.surface.isValid) live.stop()
            if (requested.get() == null) worker.postDelayed(this, 250)
        }
    }

    fun stop() = request(IsoReason.STOPPED)
    fun cancel() = request(IsoReason.CANCELLED)
    fun foregroundLost() = request(IsoReason.FOREGROUND_LOST)
    fun permissionsChanged() { denied()?.let(::request) }
    fun permissionLost() = request(IsoReason.PERMISSION_LOST)

    private fun request(reason: IsoReason) {
        live?.retire()
        if (requested.compareAndSet(null, reason)) worker.post { take.end(reason) }
    }

    private fun denied(): IsoReason? = requested.get() ?: try {
        val needsAudio = barrier.requiresMicrophone(microphone)
        if (preview?.isValid == false) IsoReason.ERROR else blocked(
            isForeground() && context.getSystemService(PowerManager::class.java)?.isInteractive == true &&
                context.getSystemService(KeyguardManager::class.java)?.isKeyguardLocked == false,
            context.checkSelfPermission(CAMERA) == PERMISSION_GRANTED,
            needsAudio,
            needsAudio && context.checkSelfPermission(RECORD_AUDIO) == PERMISSION_GRANTED,
        )
    } catch (_: Exception) {
        IsoReason.ERROR
    }

    private inner class PlatformCapture : Capture {
        private val micToken = Any()
        private lateinit var device: CameraDevice
        private var session: CameraCaptureSession? = null
        private var repeating = false
        private var liveRoute: LiveRoute<Surface>? = null
        private var combinedSequence: Int? = null
        private var handoff: IsoHandoff? = null
        private var detaching = false
        private var deviceClosed = false
        private var recorder: MediaRecorder? = null
        private var surface: Surface? = null
        private var targets = emptyList<Surface>()
        private var orientation = 0
        private var realtime = false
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
            override fun onClosed(camera: CameraDevice) {
                deviceClosed = true
                take.closed()
            }
        }

        private val sessionCallback = object : CameraCaptureSession.StateCallback() {
            override fun onConfigured(value: CameraCaptureSession) {
                if (targets.isEmpty()) {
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
            if (live != null) require(!live.revoked && live.surface.isValid && live.surface !== preview)
            output?.canonicalFile?.let { path ->
                require(path.extension == "mp4" && path.isFile && path.length() == 0L)
                require(listOf(context.noBackupFilesDir, context.filesDir).any {
                    path.path.startsWith(it.canonicalPath + File.separator)
                })
            }
            val manager = checkNotNull(context.getSystemService(CameraManager::class.java))
            val info = manager.getCameraCharacteristics(cameraId)
            realtime = info[CameraCharacteristics.SENSOR_INFO_TIMESTAMP_SOURCE] ==
                CameraCharacteristics.SENSOR_INFO_TIMESTAMP_SOURCE_REALTIME
            val map = checkNotNull(info[CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP])
            if (output != null) require(map.getOutputSizes(MediaRecorder::class.java)?.contains(size) == true)
            if (preview != null) require(map.getOutputSizes(SurfaceTexture::class.java)?.contains(size) == true)
            require(info[CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES]?.contains(fps) == true)
            val sensor = checkNotNull(info[CameraCharacteristics.SENSOR_ORIENTATION])
            orientation = when (info[CameraCharacteristics.LENS_FACING]) {
                CameraCharacteristics.LENS_FACING_FRONT -> recordingRotation(sensor, displayRotation, true)
                CameraCharacteristics.LENS_FACING_BACK -> recordingRotation(sensor, displayRotation, false)
                else -> sensor // External cameras need not rotate with the display.
            }
            check(denied() == null)
            relay.receiver = cameraCallback
            manager.openCamera(cameraId, relay, main)
        }

        @Suppress("DEPRECATION") // Camera2 list/Handler and MediaRecorder() for API 23.
        override fun configure() {
            val sourceOnly = if (output == null) live?.surface else null
            targets = captureTargets(preview, output, sourceOnly, ::prepareRecorder)
            if (live != null && output != null) {
                require(!live.revoked && live.surface.isValid)
                liveRoute = LiveRoute(targets, live.surface, ::repeatTo) { drained ->
                    live.retire()
                    main.post { live.onDetached(drained) }
                }
                targets = targets + live.surface
                require(liveCombinationAllowed(targets.size, Build.VERSION.SDK_INT) {
                    Build.VERSION.SDK_INT >= 29 && device.isSessionConfigurationSupported(
                        SessionConfiguration(
                            SessionConfiguration.SESSION_REGULAR, targets.map(::OutputConfiguration),
                            { task -> worker.post(task) }, sessionCallback,
                        ),
                    )
                })
            }
            check(denied() == null)
            device.createCaptureSession(targets, sessionCallback, worker)
        }

        @Suppress("DEPRECATION")
        private fun prepareRecorder(output: File): Surface {
            val media = if (Build.VERSION.SDK_INT >= 31) MediaRecorder(context) else MediaRecorder()
            recorder = media
            if (microphone) check(microphoneGate.acquire(micToken))
            media.setOnErrorListener { _, what, _ ->
                barrier.recorderFault(what == MediaRecorder.MEDIA_ERROR_SERVER_DIED) { request(IsoReason.ERROR) }
            }
            media.setOnInfoListener { _, what, _ ->
                if (what == MediaRecorder.MEDIA_RECORDER_INFO_MAX_FILESIZE_REACHED ||
                    what == MediaRecorder.MEDIA_RECORDER_INFO_MAX_DURATION_REACHED
                ) barrier.recorderFault { request(IsoReason.ERROR) }
            }
            if (microphone) media.setAudioSource(MediaRecorder.AudioSource.MIC)
            media.setVideoSource(MediaRecorder.VideoSource.SURFACE)
            media.setOutputFormat(MediaRecorder.OutputFormat.MPEG_4)
            media.setVideoEncoder(MediaRecorder.VideoEncoder.H264)
            media.setVideoSize(size.width, size.height)
            media.setVideoFrameRate(fps.upper)
            media.setVideoEncodingBitRate(IsoCapacity.VIDEO_BITS)
            media.setOrientationHint(orientation)
            if (microphone) {
                media.setAudioEncoder(MediaRecorder.AudioEncoder.AAC)
                media.setAudioSamplingRate(48_000)
                media.setAudioEncodingBitRate(IsoCapacity.AUDIO_BITS)
            }
            // No create/truncate flags: a lost reservation must not silently become a new file.
            ParcelFileDescriptor.open(output, ParcelFileDescriptor.MODE_READ_WRITE).use {
                check(it.statSize == 0L)
                media.setOutputFile(it.fileDescriptor)
                check(denied() == null)
                media.prepare()
            }
            return media.surface.also { surface = it }
        }

        private open inner class RecordingCallback : CameraCaptureSession.CaptureCallback() {
            override fun onCaptureStarted(s: CameraCaptureSession, r: CaptureRequest, timestamp: Long, frameNumber: Long) {
                if (s === session && r.tag === samples) samples.observe(timestamp)
            }
        }

        private val recordingCallback = RecordingCallback()
        private val liveCallback = object : RecordingCallback() {
            override fun onCaptureSequenceCompleted(s: CameraCaptureSession, id: Int, frameNumber: Long) = ended(s, id)
            override fun onCaptureSequenceAborted(s: CameraCaptureSession, id: Int) {
                if (session !== s) return
                handoff?.abort() ?: ended(s, id)
            }
            private fun ended(s: CameraCaptureSession, id: Int) {
                if (session !== s || requested.get() != null) return
                handoff?.let { it.ended(id); return }
                if (output == null) return request(IsoReason.ERROR)
                live?.retire()
                liveRoute?.sequenceEnded(id)
                if (!detaching) detachLive()
            }

            override fun onCaptureBufferLost(s: CameraCaptureSession, r: CaptureRequest, target: Surface, frameNumber: Long) {
                if (session === s && target === live?.surface) live.stop()
            }
        }

        private fun repeatTo(outputs: List<Surface>): Int {
            val template = if (output == null) CameraDevice.TEMPLATE_PREVIEW else CameraDevice.TEMPLATE_RECORD
            val withRecorder = surface in outputs
            val request = device.createCaptureRequest(template).apply {
                if (withRecorder) setTag(samples)
                outputs.forEach { addTarget(it) }
                set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, fps)
            }.build()
            check(denied() == null)
            val withLive = live != null && live.surface in outputs
            if (withLive) check(!live.revoked && live.surface.isValid)
            val callback = when {
                withLive -> liveCallback
                withRecorder -> recordingCallback
                else -> null
            }
            val id = checkNotNull(session).setRepeatingRequest(request, callback, worker)
            if (withLive && withRecorder) combinedSequence = id
            repeating = true
            return id
        }

        override fun start() {
            val route = liveRoute
            if (route == null) repeatTo(targets) else route.start()
            check(denied() == null)
            if (output != null) {
                // Shared audio was approved in the same local action. Dispatch alongside
                // the video request, not after potentially blocking MediaRecorder.start().
                onStartRequested?.let { start -> main.post { if (requested.get() == null) start() } }
                val startNs = SystemClock.elapsedRealtimeNanos()
                checkNotNull(recorder).start()
                samples.start(realtime, startNs)
                meter.start()
            }
            live?.activate()
        }

        fun pollPeak() {
            meter.poll(android.os.SystemClock.elapsedRealtime(), denied() == null) {
                checkNotNull(recorder).maxAmplitude
            }
        }

        fun detachLive() {
            val route = liveRoute ?: return
            if (session == null || requested.get() != null) return
            if (isoRequested) return request(IsoReason.STOPPED)
            if (!detaching) {
                detaching = true
                worker.postDelayed({ route.timeout() }, 2_000)
            }
            route.detach()
            if (route.needsRetry) worker.postDelayed({ detachLive() }, 50)
        }

        fun stopIsoKeepingLive() {
            if (requested.get() != null || session == null) return
            val sequence = combinedSequence
            if (sequence == null || live?.acceptingFrames != true || detaching) return request(IsoReason.ERROR)
            val transition = IsoHandoff(
                submit = { repeatTo(listOfNotNull(preview, live.surface)) },
                drained = { finalizeOffWorker() },
                fail = { request(IsoReason.ERROR) },
            )
            handoff = transition
            samples.stop(SystemClock.elapsedRealtimeNanos())
            transition.begin(sequence)
            worker.postDelayed({ transition.timeout() }, 2_000)
        }

        // Transfer exclusive ownership once. A concurrent stop-all closes the session/device
        // without touching the recorder again; the terminal callback joins both completions.
        private fun finalizeOffWorker() {
            val media = recorder ?: return
            meter.stop()
            recorder = null
            take.recorderTransferred()
            barrier.start()
            finalizeRecorder(
                launch = { job -> Thread(job, "iso-finalize").start() },
                stop = media::stop,
                release = media::release,
                dispatch = { job -> check(worker.post(job)) },
            ) { stopped, released ->
                if (microphone && released) microphoneGate.release(micToken)
                take.recorderFinished(released)
                barrier.saved(stopped, released, requested.get() ?: IsoReason.STOPPED,
                    stopAll = { request(IsoReason.ERROR) }, report = ::reportIso)
            }
        }

        fun finishLive() {
            val sink = live ?: return
            sink.retire()
            val route = liveRoute
            if (route == null) {
                val drained = !repeating || deviceClosed
                main.post { sink.onDetached(drained) }
            }
            else if (deviceClosed) route.closed() else route.timeout()
        }

        override fun stopRepeating() {
            samples.stop(SystemClock.elapsedRealtimeNanos())
            meter.stop()
            live?.retire()
            if (repeating) session?.stopRepeating()
        }

        // Ordinary local stops can stall on storage too. The same ownership barrier
        // keeps the file private and the process gate closed until release completes.
        override fun stop() = finalizeOffWorker()

        override fun release() {
            meter.stop()
            targets = emptyList()
            val media = recorder
            recorder = null
            val current = session
            session = null // Its eventual onClosed is intentional, not a capture failure.
            val encoderSurface = surface
            surface = null
            try {
                current?.close()
            } finally {
                try {
                    media?.release()
                    if (microphone && media != null) microphoneGate.release(micToken)
                } finally {
                    encoderSurface?.release()
                }
            }
        }

        override fun closeCamera() = device.close()
    }
}
