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
import android.media.AudioFormat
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
import studio.conspect.cast.tv.live.media.PublishClock
import java.util.concurrent.atomic.AtomicBoolean

/**
 * The phone camera for the live rig (#1070): Camera2 into a YUV ImageReader at the encoder's size, each image offered
 * to the encoder on the camera's own thread and closed at once (never held: see [LiveVideoEncoder.offer]). Holds the
 * shared camera gate, so it never fights the ISO recorder. Un-mirrored pixels, as agreed with the receiver.
 * A failure (disconnect, error, gate taken) goes to `failed`, and the rig restarts this source only.
 */
internal class CameraVideoSource(private val context: Context, private val cameraId: String) : VideoSource {
    private val manager = context.getSystemService(CameraManager::class.java)
    override val domain: PublishClock.Domain = runCatching {
        if (manager.getCameraCharacteristics(cameraId)[CameraCharacteristics.SENSOR_INFO_TIMESTAMP_SOURCE] ==
            CameraCharacteristics.SENSOR_INFO_TIMESTAMP_SOURCE_REALTIME) PublishClock.Domain.BOOTTIME else PublishClock.Domain.MONOTONIC
    }.getOrDefault(PublishClock.Domain.MONOTONIC)

    private var thread: HandlerThread? = null
    private var device: CameraDevice? = null
    private var reader: ImageReader? = null
    private val token = Any()
    private val active = AtomicBoolean()

    @SuppressLint("MissingPermission") // checked just below; a revoked grant fails the open, which goes to failed
    override fun start(encoder: LiveVideoEncoder, cfg: LiveVideoConfig, failed: (Exception) -> Unit) {
        if (context.checkSelfPermission(CAMERA) != PERMISSION_GRANTED) { failed(SecurityException("camera")); return }
        if (!cameraGate.acquire(token)) { failed(IllegalStateException("camera busy")); return }
        active.set(true)
        val t = HandlerThread("live-camera").apply { start() }; thread = t
        val h = Handler(t.looper)
        val r = ImageReader.newInstance(cfg.width, cfg.height, ImageFormat.YUV_420_888, 3); reader = r
        r.setOnImageAvailableListener({ rd ->
            val img = runCatching { rd.acquireLatestImage() }.getOrNull() ?: return@setOnImageAvailableListener
            try { if (active.get()) encoder.offer(img) { active.get() } } finally { img.close() }
        }, h)
        val fail = { e: Exception -> if (active.get()) failed(e) }
        try {
            manager.openCamera(cameraId, object : CameraDevice.StateCallback() {
                override fun onOpened(d: CameraDevice) {
                    if (!active.get()) { d.close(); return }
                    device = d
                    @Suppress("DEPRECATION")
                    d.createCaptureSession(listOf(r.surface), object : CameraCaptureSession.StateCallback() {
                        override fun onConfigured(s: CameraCaptureSession) {
                            runCatching {
                                val req = d.createCaptureRequest(CameraDevice.TEMPLATE_RECORD).apply {
                                    addTarget(r.surface)
                                    set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, Range(cfg.fps, cfg.fps))
                                }.build()
                                s.setRepeatingRequest(req, null, h)
                            }.onFailure { fail(it as? Exception ?: RuntimeException(it)) }
                        }
                        override fun onConfigureFailed(s: CameraCaptureSession) { fail(IllegalStateException("session")) }
                    }, h)
                }
                override fun onDisconnected(d: CameraDevice) { d.close(); fail(IllegalStateException("disconnected")) }
                override fun onError(d: CameraDevice, error: Int) { d.close(); fail(IllegalStateException("camera error $error")) }
            }, h)
        } catch (e: Exception) { fail(e) }
    }

    override fun stop() {
        active.set(false)
        runCatching { device?.close() }; device = null
        runCatching { reader?.close() }; reader = null
        thread?.quitSafely(); thread = null
        cameraGate.release(token)
    }
}

/**
 * The phone microphone for the live rig: AudioRecord (VOICE_COMMUNICATION, so echo cancellation sees the return)
 * in 1024-sample 48 kHz mono blocks, stamped at capture from the record timestamp when available. Own thread at
 * audio priority. Holds the shared microphone gate. Muting is the rig's gate (silence), not a stop.
 */
internal class MicAudioSource(private val context: Context) : AudioSource {
    private val stop = AtomicBoolean()
    private var t: Thread? = null
    private val token = Any()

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
                    // Capture time of the block's first sample: the record timestamp (API 24) maps a frame to its time.
                    val ns = if (rec.getTimestamp(ts, AudioTimestamp.TIMEBASE_MONOTONIC) == AudioRecord.SUCCESS)
                        ts.nanoTime + (frames - ts.framePosition) * 1_000_000_000L / 48_000
                    else System.nanoTime() - block.size * 1_000_000_000L / 48_000
                    sink(block, ns)
                    frames += block.size
                }
            } catch (e: Exception) {
                if (!stop.get()) failed(e)
            } finally {
                runCatching { rec?.stop() }; runCatching { rec?.release() }
                microphoneGate.release(token)
            }
        }, "live-mic").apply { start() }
    }

    override fun stop() { stop.set(true); t?.join(1_000); t = null }

    private object AudioTimestamp { const val TIMEBASE_MONOTONIC = android.media.AudioTimestamp.TIMEBASE_MONOTONIC }
}
