package studio.conspect.cast.tv.live.service

import android.Manifest.permission.CAMERA
import android.Manifest.permission.RECORD_AUDIO
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.graphics.ImageFormat
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.ImageReader
import android.media.MediaRecorder
import android.os.Handler
import android.os.HandlerThread
import android.util.Range
import studio.conspect.cast.tv.iso.camera.cameraGate
import studio.conspect.cast.tv.iso.camera.microphoneGate
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.media.LiveVideoEncoder
import studio.conspect.cast.tv.live.media.GuardedHandler
import studio.conspect.cast.tv.live.media.PublishClock
import studio.conspect.cast.tv.live.media.asException
import studio.conspect.cast.tv.live.media.guard
import java.util.concurrent.atomic.AtomicBoolean

/**
 * The on-screen preview surface of the live screen, shared with the service's camera (one process). The screen sets
 * it while visible and clears it when its surface goes; the live camera adds it as a second capture target, so the
 * person sees exactly what is sent, and drops it again without touching what is sent.
 */
internal object LivePreview {
    @Volatile var surface: android.view.Surface? = null
        private set
    private val listeners = java.util.concurrent.CopyOnWriteArrayList<() -> Unit>()
    fun set(s: android.view.Surface?) { if (s !== surface) { surface = s; listeners.forEach { it() } } }
    fun listen(l: () -> Unit) { listeners += l }
    fun unlisten(l: () -> Unit) { listeners -= l }
    private val releaseListeners = java.util.concurrent.CopyOnWriteArrayList<() -> Unit>()
    fun listenForCameraRelease(l: () -> Unit) { releaseListeners += l }
    fun unlistenForCameraRelease(l: () -> Unit) { releaseListeners -= l }
    fun cameraReleased() { releaseListeners.forEach { it() } }
    /** True while the service's camera owns the device (the screen then does not open its own preview camera). */
    @Volatile var liveCameraOpen = false
}

/**
 * Where the return is heard (#1070 (a)): headphones when any are connected (wired, USB, Bluetooth), else the
 * loudspeaker, never the earpiece (a phone on a stand). Echo cancellation is on for the mic whenever the return is
 * on the speaker. [ReturnRoute.watch] follows the devices for one return leg.
 */
internal enum class ReturnOutput { HEADPHONES, SPEAKER }

internal object ReturnRoute {
    private val HEADPHONE_TYPES = setOf(
        AudioDeviceInfo.TYPE_WIRED_HEADPHONES, AudioDeviceInfo.TYPE_WIRED_HEADSET,
        AudioDeviceInfo.TYPE_USB_HEADSET, AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
        AudioDeviceInfo.TYPE_BLUETOOTH_A2DP, 26 /* TYPE_BLE_HEADSET, API 31 */)

    fun choose(outputTypes: Collection<Int>, preferSpeaker: Boolean = false): ReturnOutput =
        if (!preferSpeaker && outputTypes.any { it in HEADPHONE_TYPES }) ReturnOutput.HEADPHONES else ReturnOutput.SPEAKER

    /** Echo cancellation is needed when the return comes out of the loudspeaker next to the mic. */
    fun needsEchoCancel(o: ReturnOutput) = o == ReturnOutput.SPEAKER

    /** A media output (e.g. A2DP) need not be a communication device. Only report accepted requests. */
    fun <T> select(devices: List<T>, type: (T) -> Int, request: (T) -> Boolean): ReturnOutput? {
        if (devices.any { type(it) in HEADPHONE_TYPES && request(it) }) return ReturnOutput.HEADPHONES
        if (devices.any { type(it) == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER && request(it) }) return ReturnOutput.SPEAKER
        return null
    }

    /** Never set the audio mode: the call detector must not mistake our playback for a call. */
    @Suppress("DEPRECATION")
    fun watch(am: AudioManager, publish: (ReturnOutput?) -> Unit): ReturnRouteWatch {
        var selected = false
        var previousSpeaker: Boolean? = null
        fun release() {
            if (android.os.Build.VERSION.SDK_INT >= 31) {
                if (selected) am.clearCommunicationDevice()
                selected = false
            } else {
                previousSpeaker?.let { am.isSpeakerphoneOn = it }
                previousSpeaker = null
            }
        }
        return ReturnRouteWatch(subscribe = { refresh ->
            val callback = object : AudioDeviceCallback() {
                override fun onAudioDevicesAdded(addedDevices: Array<AudioDeviceInfo>) = refresh()
                override fun onAudioDevicesRemoved(removedDevices: Array<AudioDeviceInfo>) = refresh()
            }
            am.registerAudioDeviceCallback(callback, Handler(android.os.Looper.getMainLooper()))
            val unregister: () -> Unit = { am.unregisterAudioDeviceCallback(callback) }
            unregister
        }, route = {
            if (android.os.Build.VERSION.SDK_INT >= 31) {
                // A headset may disappear between enumeration and the request. Still try the speaker.
                val output = select(am.availableCommunicationDevices, { it.type }) { device ->
                    try { am.setCommunicationDevice(device) } catch (_: IllegalArgumentException) { false }
                }
                if (output != null) selected = true else release()
                output
            } else {
                val choice = choose(am.getDevices(AudioManager.GET_DEVICES_OUTPUTS).map { it.type })
                val speaker = choice == ReturnOutput.SPEAKER
                val current = am.isSpeakerphoneOn
                if (current != speaker) {
                    if (previousSpeaker == null) previousSpeaker = current
                    am.isSpeakerphoneOn = speaker
                }
                choice
            }
        }, publish = publish, release = ::release)
    }
}

/** One per start. Serialize main-thread device callbacks with rig teardown, including callbacks already queued. */
internal class ReturnRouteWatch(private val subscribe: (() -> Unit) -> (() -> Unit),
    private val route: () -> ReturnOutput?, private val publish: (ReturnOutput?) -> Unit,
    private val release: () -> Unit = {}) {
    private var active = false
    private var unsubscribe: (() -> Unit)? = null
    private var output: ReturnOutput? = null

    @Synchronized fun start() {
        if (active) return
        active = true
        // Even if registration fails, still try the initial route.
        unsubscribe = runCatching { subscribe(::refresh) }.getOrNull()
        refresh()
    }

    @Synchronized private fun refresh() {
        if (!active) return
        val next = runCatching { route() }.getOrNull()
        if (output != next) { output = next; publish(next) }
    }

    @Synchronized fun stop() {
        if (!active) return
        active = false
        runCatching { unsubscribe?.invoke() }
        unsubscribe = null
        runCatching { release() }
        output = null
        publish(null)
    }
}

/** The live screen's return picture-in-picture surface (one process), like [LivePreview]. */
internal object ReturnPreview {
    val slot = studio.conspect.cast.tv.live.media.ReturnSurfaceSlot<android.view.Surface>()
}

/** Deduplicates snapshots while accepting each state transition once per player generation. */
internal class ReturnStateGate {
    private var generation = Long.MIN_VALUE
    private var last: studio.conspect.cast.tv.live.session.LegState? = null
    @Synchronized fun begin(value: Long) { generation = value; last = null }
    @Synchronized fun accept(value: Long, state: studio.conspect.cast.tv.live.session.LegState): Boolean {
        if (generation != value || state == last) return false
        last = state
        return true
    }
}

/**
 * The engine's return over MoQ ([MoqReturnPlayer]) as the rig's [ReturnLeg]: the mix-minus output, audio at the live
 * edge (USAGE_VOICE_COMMUNICATION, so the mic's echo canceller hears it as far-end), the picture on the PiP surface
 * whenever one is shown. A held leg (auth, session) is resumed by the rig's supervisor path, never by a stop.
 */
internal class MoqReturnLeg(private val context: Context, private val leases: studio.conspect.cast.tv.live.session.LeaseSource,
    private val tls: studio.conspect.cast.tv.live.moq.MoqTls, private val changed: () -> Unit) : ReturnLeg {
    private var player: studio.conspect.cast.tv.live.moq.MoqReturnPlayer? = null
    private var route: ReturnRouteWatch? = null
    @Volatile private var live = false
    override val playing: Boolean get() = live
    @Volatile private var generation = 0L
    private val stateGate = ReturnStateGate()
    override val state: studio.conspect.cast.tv.live.session.LegState?
        get() = player?.currentState
    /** For the CI evidence: the player's own counters. */
    val player_: studio.conspect.cast.tv.live.moq.MoqReturnPlayer? get() = player

    override fun start() {
        if (player != null) return
        val mine = ++generation
        stateGate.begin(mine)
        val next = studio.conspect.cast.tv.live.moq.MoqReturnPlayer(leases, null, tls, { st ->
            // The leg's state by kind and failure class only (never a URL or ticket): the combined round's return
            // never played in run 51862616491 with nothing in logcat to say why.
            android.util.Log.i("LiveReturn", "return state ${st.javaClass.simpleName}" +
                ((st as? studio.conspect.cast.tv.live.session.LegState.Held)?.let { " failure=${it.failure.javaClass.simpleName}" } ?: ""))
            if (generation == mine && stateGate.accept(mine, st)) {
                live = st is studio.conspect.cast.tv.live.session.LegState.Live
                changed()
            }
        }, stage = { android.util.Log.i("LiveReturn", "return stage $it") }, surfaceSlot = ReturnPreview.slot)
        player = next
        try {
            route = context.getSystemService(AudioManager::class.java)?.let { am ->
                ReturnRoute.watch(am) { value ->
                    output = value
                    if (generation == mine) changed()
                }
            }
            route?.start()
            android.util.Log.i("LiveReturn", "return start output=$output")
            next.start()
            val state = next.currentState
            live = state is studio.conspect.cast.tv.live.session.LegState.Live
            if (stateGate.accept(mine, state)) changed()
        } catch (e: Exception) {
            stop()
            throw e
        }
    }
    override fun resume() { player?.resume() }
    override fun stop() {
        generation++
        try { player?.stop() } finally {
            player = null
            route?.stop(); route = null
            live = false
        }
    }
    /** Where the return is heard now (the screen names it). */
    @Volatile var output: ReturnOutput? = null
        private set
    override fun networkChanged() { player?.networkChanged() }
}

/**
 * The phone camera for the live rig (#1070): Camera2 into a YUV ImageReader at the encoder's size, each image offered
 * to the encoder on the camera's own thread and closed at once (never held: see [LiveVideoEncoder.offer]). Holds the
 * shared camera gate, so it never fights the ISO recorder. Un-mirrored pixels, as agreed with the receiver.
 * A failure (disconnect, error, gate taken) goes to `failed`, and the rig restarts this source only.
 */
internal class CameraVideoSource(private val context: Context, initialId: String) : VideoSource {
    /** The camera the next [start] opens (a switch changes it between a stop and a start: lead, #1070). */
    @Volatile override var cameraId: String = initialId
        private set
    /** What limits the frame rate (lead, run 51873903508: 10 fps at the receiver): every 5 s, frames delivered by the
     *  camera, taken by the encoder, the slowest hand-off (copy + queue) and the camera's own frame spacing. */
    private val rate = CameraRate(delivered = { fps ->
        deliveredFps = fps
        slowNote.period(fps, exposureNs, android.os.SystemClock.elapsedRealtime())
    }) { line -> android.util.Log.i("LiveCamera", line + " exposure_ms=${exposureNs?.let { it / 1_000_000.0 } ?: -1}") }
    /** The last capture result's exposure time (SENSOR_EXPOSURE_TIME), for the slow camera's line. */
    @Volatile private var exposureNs: Long? = null
    private var slowNote = SlowCameraNote(30)
    /** "Camera is slow: N fps" once it has lasted (lead, run 51983225529), or null. */
    override val slowCamera: String? get() = slowNote.line
    /** Frames a second the camera delivered over the last 5 s (null before the first period, and after a start). */
    @Volatile override var deliveredFps: Double? = null
        private set
    private val manager = context.getSystemService(CameraManager::class.java)
    private val factsById = java.util.concurrent.ConcurrentHashMap<String, CameraCharacteristics>()
    private fun facts(id: String = cameraId): CameraCharacteristics? = factsById[id]
        ?: runCatching { manager.getCameraCharacteristics(id) }.getOrNull()?.also { factsById[id] = it }
    override val sensorDeg: Int get() = facts()?.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 90
    override val front: Boolean get() = facts()?.get(CameraCharacteristics.LENS_FACING) == CameraCharacteristics.LENS_FACING_FRONT
    /** The current camera's clock (each camera says its own: a switch may change it, so it is read per frame). */
    override val domain: PublishClock.Domain get() =
        if (facts()?.get(CameraCharacteristics.SENSOR_INFO_TIMESTAMP_SOURCE) ==
            CameraCharacteristics.SENSOR_INFO_TIMESTAMP_SOURCE_REALTIME) PublishClock.Domain.BOOTTIME else PublishClock.Domain.MONOTONIC
    override val cameras: List<Cam> get() = cameraList(manager)
    /** Only between a [stop] and a [start] (the rig's thread). */
    override fun select(id: String) { if (cameras.any { it.id == id }) cameraId = id }

    private var thread: HandlerThread? = null
    @Volatile private var device: CameraDevice? = null
    private var reader: ImageReader? = null
    private val token = Any()
    private val openLock = Any()
    // Camera2 can deliver onOpened after stop has retired the image reader's handler.
    private val openCallbacks = GuardedHandler(android.os.Looper.getMainLooper(), "camera open") { e ->
        android.util.Log.w("LiveCamera", "camera callback failed: ${e.javaClass.simpleName}")
    }
    private val active = AtomicBoolean()
    /** Bumped by each [stop]: a callback of an earlier start (a device closing late) can never fail the current one. */
    @Volatile private var run = 0
    /** Debug lab stress only: the next [start] opens the other camera (the same path as the person's switch). */
    internal fun labOtherCamera() { CameraChoice.next(cameras, cameraId)?.let { cameraId = it } }

    /** GL mode: the fan-out's ingest Surface is the only target; it takes no preview (the fan-out draws it). */
    private var glTarget: android.view.Surface? = null

    override fun startToSurface(surface: android.view.Surface, cfg: LiveVideoConfig, sized: (Int, Int) -> Unit,
                                failed: (Exception) -> Unit): Boolean {
        glTarget = surface
        start(null, cfg, failed, sized)
        return true
    }

    override fun glFrame(timestampNs: Long) { diagnostic("rate") { rate.frame(true, 0, timestampNs) } }

    override fun start(encoder: studio.conspect.cast.tv.live.media.FrameSink, cfg: LiveVideoConfig, failed: (Exception) -> Unit) {
        glTarget = null
        start(encoder, cfg, failed) { _, _ -> }
    }

    @SuppressLint("MissingPermission") // checked just below; a revoked grant fails the open, which goes to failed
    private fun start(encoder: studio.conspect.cast.tv.live.media.FrameSink?, cfg: LiveVideoConfig, failed: (Exception) -> Unit,
                      sized: (Int, Int) -> Unit) {
        if (context.checkSelfPermission(CAMERA) != PERMISSION_GRANTED) { failed(SecurityException("camera")); return }
        if (!cameraGate.acquire(token)) { failed(IllegalStateException("camera busy")); return }
        active.set(true)
        val myRun = run
        val fail = { e: Exception ->
            // The reason in logcat (no URLs or tokens here): the CI per-leg logcat is the only place a camera fault shows.
            android.util.Log.w("LiveCamera", "camera source failed: ${e.javaClass.simpleName}: ${e.message}")
            if (active.get() && run == myRun) failed(e)
        }
        val t = HandlerThread("live-camera").apply { start() }; thread = t
        // Fault boundary (lead, run 51890651300): nothing on the camera thread can take the process down.
        val h: Handler = GuardedHandler(t.looper, "camera", fail)
        // Only a size the camera lists for YUV output configures a session (run 51856589238: 640x360 on the emulator
        // camera sent no frame in 20 s). The encoder scales the larger frame down to its own size.
        val openId = cameraId
        val info = facts(openId)
        val map = info?.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
        val listed = runCatching { map?.getOutputSizes(ImageFormat.YUV_420_888)?.map { it.width to it.height } }.getOrNull().orEmpty()
        // Only sizes this camera gives at the configured rate (lead: the rate is kept after a switch; a smaller
        // camera feeds the same sent size, which the encoders resample to).
        val atRate = CameraChoice.sizesForRate(listed, { (w, h) ->
            runCatching { map?.getOutputMinFrameDuration(ImageFormat.YUV_420_888, android.util.Size(w, h)) }.getOrNull() ?: 0L }, cfg.fps)
        val sizes = atRate.sizes
        // No size reaches the rate: the fastest sizes this camera has, and the log says so (lead).
        if (!atRate.reached) android.util.Log.w("LiveCamera", "no size reaches ${cfg.fps} fps; the fastest sizes are used")
        val (cw, ch) = captureSize(sizes, cfg.width, cfg.height)
        // Lead (#1156): exact range first. With MANUAL_SENSOR the exposure cap at 1/fps (CameraChoice.ratePlan) needs
        // our own exposure loop (AE off); not wired yet, so such a camera takes the third way and says low light.
        val plan = CameraChoice.ratePlan(info?.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            ?.map { it.lower to it.upper }.orEmpty(), cfg.fps, manualSensor = false)
        fpsRange = plan.range
        deliveredFps = null
        slowNote = SlowCameraNote(cfg.fps)
        android.util.Log.i("LiveCamera", "rate range ${plan.range.first}-${plan.range.second} for ${cfg.fps} fps")
        android.util.Log.i("LiveCamera", "capture ${cw}x$ch for ${cfg.width}x${cfg.height} (${sizes.size} sizes listed)")
        sized(cw, ch)
        val r = if (encoder != null) ImageReader.newInstance(cw, ch, ImageFormat.YUV_420_888, 3) else null
        reader = r
        if (encoder != null) r?.setOnImageAvailableListener({ rd -> guard("camera", fail) {
            val img = runCatching { rd.acquireLatestImage() }.getOrNull() ?: return@guard
            // Everything read from [img] is read before close (run 51890651300: the timestamp read after close threw
            // on the camera thread and took the process down).
            val ts = img.timestamp
            val t0 = System.nanoTime()
            val took = try { active.get() && encoder?.offer(img) { active.get() } == true } finally { img.close() }
            diagnostic("rate") { rate.frame(took, System.nanoTime() - t0, ts) }
        } }, h)
        handler = h; fps = cfg.fps; onFail = fail
        if (encoder != null) LivePreview.listen(previewChanged)
        LivePreview.liveCameraOpen = true
        try {
            manager.openCamera(openId, object : CameraDevice.StateCallback() {
                override fun onOpened(d: CameraDevice) { guard("camera", fail) {
                    val adopted = synchronized(openLock) {
                        if (!active.get() || run != myRun) false else { device = d; true }
                    }
                    if (!adopted) { d.close(); return@guard }
                    h.post { if (active.get() && run == myRun && device === d) session() }
                } }
                override fun onDisconnected(d: CameraDevice) { guard("camera", fail) { d.close(); fail(IllegalStateException("disconnected")) } }
                override fun onError(d: CameraDevice, error: Int) { guard("camera", fail) { d.close(); fail(IllegalStateException("camera error $error")) } }
            }, openCallbacks)
        } catch (e: Exception) { fail(e) }
    }

    private var handler: Handler? = null
    private var fps = 30
    private var fpsRange: Pair<Int, Int> = 30 to 30
    private var onFail: (Exception) -> Unit = {}
    private var session: CameraCaptureSession? = null
    private var previewInSession: android.view.Surface? = null
    private val previewChanged: () -> Unit = { handler?.post { if (active.get() && LivePreview.surface !== previewInSession) session() } }

    /** Camera thread. (Re)build the capture session: the encoder's reader, plus the screen's preview when shown. */
    /**
     * The current session's generation. A rebuild (the preview surface came or went) closes the old session, and
     * a callback or repeating request still in flight for it then throws "Session has been closed". That is the
     * normal hand-over, not a camera failure (lead, run 51904479070: two such throws put "Camera could not start"
     * over a live picture). Only the current generation can fail the source.
     */
    private var generation = 0

    private fun session() {
        val d = device ?: return; val h = handler ?: return
        val r = reader?.surface ?: glTarget ?: return
        val preview = if (glTarget != null) null else LivePreview.surface?.takeIf { it.isValid }
        previewInSession = preview
        val gen = ++generation
        val current = { gen == generation }
        runCatching { session?.close() }; session = null
        val onFail: (Exception) -> Unit = { e ->
            if (current()) this.onFail(e)
            else { android.util.Log.i("LiveCamera", "old session ended: ${e.javaClass.simpleName}") }
        }
        val targets = listOfNotNull(r, preview)
        try {
            @Suppress("DEPRECATION")
            d.createCaptureSession(targets, object : CameraCaptureSession.StateCallback() {
                override fun onConfigured(s: CameraCaptureSession) { guard("camera", onFail) {
                    if (!active.get() || !current()) { s.close(); return@guard }
                    session = s
                    runCatching {
                        val req = d.createCaptureRequest(CameraDevice.TEMPLATE_RECORD).apply {
                            targets.forEach { addTarget(it) }
                            set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, Range(fpsRange.first, fpsRange.second))
                        }.build()
                        s.setRepeatingRequest(req, object : CameraCaptureSession.CaptureCallback() {
                            override fun onCaptureCompleted(cs: CameraCaptureSession, rq: CaptureRequest,
                                                            result: android.hardware.camera2.TotalCaptureResult) {
                                exposureNs = result.get(android.hardware.camera2.CaptureResult.SENSOR_EXPOSURE_TIME)
                            }
                        }, h)
                    }.onFailure { onFail(it as? Exception ?: RuntimeException(it)) }
                } }
                override fun onConfigureFailed(s: CameraCaptureSession) { guard("camera", onFail) {
                    // A preview surface that went away between the check and the build: send without it.
                    if (preview != null && LivePreview.surface !== preview) session() else onFail(IllegalStateException("session"))
                } }
            }, h)
        } catch (e: Exception) {
            if (preview != null) { LivePreview.set(null); session() } else onFail(e)
        }
    }

    override fun stop() {
        val d = synchronized(openLock) {
            active.set(false)
            run++
            device.also { device = null }
        }
        LivePreview.unlisten(previewChanged)
        // On the camera thread, after any frame callback in progress (lead, run 51959080246): closing the reader closes
        // its images, and a plane buffer read after that is a native crash no catch can hold.
        val s = session; val r = reader; val t = thread; val h = handler
        session = null; reader = null; thread = null; handler = null
        val closed = java.util.concurrent.CountDownLatch(1)
        val close = { runCatching { s?.close() }; runCatching { d?.close() }; runCatching { r?.close() }; closed.countDown() }
        // The rig thread waits (bounded) so the next start opens the camera only after this device is closed: no
        // eviction of our own device, no "camera in use". Never on the main thread.
        val here = android.os.Looper.myLooper()
        val mayWait = here != android.os.Looper.getMainLooper() && here != t?.looper
        if (h != null && h.post(close)) {
            if (mayWait && !closed.await(STOP_WAIT_MS, java.util.concurrent.TimeUnit.MILLISECONDS))
                android.util.Log.w("LiveCamera", "camera close still running after ${STOP_WAIT_MS} ms")
            t?.quitSafely()
        } else {
            // The thread is gone or going: its last callback must be out before the reader closes under it.
            t?.quitSafely()
            if (mayWait) t?.join(STOP_WAIT_MS)
            if (t == null || !t.isAlive) close()
            else {
                // Session and device may close from any thread; only the reader's images are read by the callback.
                runCatching { s?.close() }; runCatching { d?.close() }
                android.util.Log.w("LiveCamera", "camera thread still busy; reader left open")
            }
        }
        LivePreview.liveCameraOpen = false
        cameraGate.release(token)
        LivePreview.cameraReleased()
    }

    private companion object { const val STOP_WAIT_MS = 1_500L }
}

/** The device's usable cameras. A camera that disappears during enumeration does not hide the others. */
internal fun cameraList(m: CameraManager?): List<Cam> {
    if (m == null) return emptyList()
    val ids = runCatching { m.cameraIdList }.getOrElse { return emptyList() }
    return ids.mapNotNull { id ->
        runCatching {
            val c = m.getCameraCharacteristics(id)
            val yuv = c[CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP]?.getOutputSizes(ImageFormat.YUV_420_888)?.size ?: 0
            // Lead: only cameras the live path can open and read (BACKWARD_COMPATIBLE with a YUV output).
            if (!CameraChoice.usable(c[CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES], yuv)) null
            else Cam(id, c[CameraCharacteristics.LENS_FACING] == CameraCharacteristics.LENS_FACING_FRONT)
        }.getOrNull()
    }
}

/**
 * The phone microphone for the live rig: AudioRecord (VOICE_COMMUNICATION, so echo cancellation sees the return)
 * in 1024-sample 48 kHz mono blocks, stamped at capture from the record timestamp when available. Own thread at
 * audio priority. Holds the shared microphone gate. Muting is the rig's gate (silence), not a stop.
 */
internal class MicAudioSource(private val context: Context) : AudioSource {
    /** The last block's level, 0..[MicLevel.STEPS] (the meter on the live screen; shown even when muted for live). */
    @Volatile override var level = 0
        private set
    private val stop = AtomicBoolean()
    private var t: Thread? = null
    private val token = Any()
    @Volatile private var aec: android.media.audiofx.AcousticEchoCanceler? = null
    /** The echo canceller is attached and enabled (reported; the emulator often has none). */
    val echoCancelOn: Boolean get() = aec?.enabled == true

    @SuppressLint("MissingPermission")
    override fun start(sink: (ShortArray, Long) -> Unit, failed: (Exception) -> Unit) {
        if (context.checkSelfPermission(RECORD_AUDIO) != PERMISSION_GRANTED) { failed(SecurityException("mic")); return }
        if (!microphoneGate.acquire(token)) { failed(IllegalStateException("mic busy")); return }
        stop.set(false)
        t = Thread({
            android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_AUDIO)
            var rec: AudioRecord? = null
            try {
                val min = AudioRecord.getMinBufferSize(48_000, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT)
                rec = AudioRecord(MediaRecorder.AudioSource.VOICE_COMMUNICATION, 48_000, AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT, maxOf(min, 1024 * 2 * 4))
                check(rec.state == AudioRecord.STATE_INITIALIZED) { "mic init" }
                // VOICE_COMMUNICATION usually brings the platform AEC; attach it explicitly so the return on the
                // speaker is cancelled from what we send (the engine's mix-minus already keeps our mic out of it).
                aec = if (android.media.audiofx.AcousticEchoCanceler.isAvailable())
                    runCatching { android.media.audiofx.AcousticEchoCanceler.create(rec.audioSessionId)?.apply { enabled = true } }.getOrNull()
                    else null
                rec.startRecording()
                val ts = android.media.AudioTimestamp()
                var frames = 0L
                while (!stop.get()) {
                    val block = ShortArray(1024)
                    var n = 0
                    while (n < block.size && !stop.get()) {
                        val r = rec.read(block, n, block.size - n)
                        check(r >= 0) { "mic read $r" }
                        n += r
                    }
                    if (stop.get()) break
                    studio.conspect.cast.tv.live.media.Faults.maybeThrow("mic")
                    level = MicLevel.of(block)
                    // Capture time of the block's first sample: the record timestamp (API 24) maps a frame to its time.
                    val ns = if (rec.getTimestamp(ts, AudioTimestamp.TIMEBASE_MONOTONIC) == AudioRecord.SUCCESS)
                        ts.nanoTime + (frames - ts.framePosition) * 1_000_000_000L / 48_000
                    else System.nanoTime() - block.size * 1_000_000_000L / 48_000
                    sink(block, ns)
                    frames += block.size
                }
            } catch (e: Throwable) {
                // Fault boundary: any throwable on the mic thread is "the mic failed" (the rig restarts the mic only).
                studio.conspect.cast.tv.live.media.Faults.report("mic", e)
                if (!stop.get()) runCatching { failed(e.asException("mic")) }
            } finally {
                runCatching { aec?.release() }; aec = null
                runCatching { rec?.stop() }; runCatching { rec?.release() }
                microphoneGate.release(token)
            }
        }, "live-mic").apply { start() }
    }

    override fun stop() { stop.set(true); t?.join(1_000); t = null }

    private object AudioTimestamp { const val TIMEBASE_MONOTONIC = android.media.AudioTimestamp.TIMEBASE_MONOTONIC }
}

/** The mic meter: peak of a 21 ms block on a dBFS scale, -54..0 dB in [STEPS] steps (the boards' 8-segment meter). */
internal object MicLevel {
    const val STEPS = 8
    fun of(block: ShortArray): Int {
        var peak = 0
        for (v in block) { val a = kotlin.math.abs(v.toInt()); if (a > peak) peak = a }
        if (peak <= 0) return 0
        val db = 20 * kotlin.math.log10(peak / 32768.0)
        return kotlin.math.round((db + 54) / 54 * STEPS).toInt().coerceIn(0, STEPS)
    }
}

/**
 * The capture size for an encoder of [w]x[h] (pure). The listed size itself if offered; else the smallest listed size
 * of the same aspect that is at least as large; else the smallest listed size at least as large (the encoder then
 * scales, with some stretch); else the largest listed. Nothing listed: the request itself (old devices).
 */
internal fun captureSize(listed: List<Pair<Int, Int>>, w: Int, h: Int): Pair<Int, Int> {
    if (listed.isEmpty() || (w to h) in listed) return w to h
    val big = listed.filter { (a, b) -> a >= w && b >= h }.sortedBy { (a, b) -> a.toLong() * b }
    return big.firstOrNull { (a, b) -> a.toLong() * h == b.toLong() * w } ?: big.firstOrNull()
        ?: listed.maxBy { (a, b) -> a.toLong() * b }
}

/** Pure counter behind the "LiveCamera rate" line; [log] gets one line per [periodNs] of camera time. */
internal class CameraRate(private val periodNs: Long = 5_000_000_000L,
                          private val stages: () -> String = { studio.conspect.cast.tv.live.media.MediaStages.frames.drain() },
                          private val delivered: (Double) -> Unit = {},
                          private val log: (String) -> Unit) {
    private var since = Long.MIN_VALUE
    private var arrived = 0; private var taken = 0
    private var maxHandNs = 0L; private var lastTs = Long.MIN_VALUE; private var maxGapNs = 0L

    fun frame(took: Boolean, handNs: Long, timestampNs: Long) {
        if (since == Long.MIN_VALUE) since = timestampNs
        arrived++; if (took) taken++
        maxHandNs = maxOf(maxHandNs, handNs)
        if (lastTs != Long.MIN_VALUE) maxGapNs = maxOf(maxGapNs, timestampNs - lastTs)
        lastTs = timestampNs
        val span = timestampNs - since
        if (span >= periodNs) {
            delivered(arrived * 1e9 / span)
            log("rate camera_fps=${"%.1f".format(java.util.Locale.ROOT, arrived * 1e9 / span)} " +
                "taken_fps=${"%.1f".format(java.util.Locale.ROOT, taken * 1e9 / span)} hand_max_ms=${maxHandNs / 1_000_000} " +
                "camera_gap_max_ms=${maxGapNs / 1_000_000}" + stages().let { if (it.isEmpty()) "" else " stages=$it" })
            since = timestampNs; arrived = 0; taken = 0; maxHandNs = 0; maxGapNs = 0
        }
    }
}

/** A diagnostic never takes a source down: any throwable from [block] is logged once per [what] and dropped. */
internal inline fun diagnostic(what: String, block: () -> Unit) {
    try { block() } catch (t: Throwable) { DiagnosticFaults.report(what, t) }
}

internal object DiagnosticFaults {
    private val seen = java.util.concurrent.ConcurrentHashMap.newKeySet<String>()
    @Volatile var sink: (String) -> Unit = { line -> runCatching { android.util.Log.w("LiveDiag", line) } }
    fun report(what: String, t: Throwable) {
        if (seen.add(what)) sink("diagnostic $what failed: ${t.javaClass.simpleName}")
    }
}
