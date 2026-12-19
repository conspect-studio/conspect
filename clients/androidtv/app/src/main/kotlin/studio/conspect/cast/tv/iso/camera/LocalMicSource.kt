package studio.conspect.cast.tv.iso.camera

import android.Manifest.permission.RECORD_AUDIO
import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.content.Context
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock

// Never compete with MediaRecorder for the microphone. An uncertain release keeps the gate.
internal val microphoneGate = CameraGate()

/** Sample index within this run, not a physical timestamp. A gap means local reads were dropped. */
internal data class MicChunk(val first: Long, val count: Int)

/** One replaceable chunk, mono signed PCM16 at 48 kHz. No consumer callback on the audio thread. */
internal class MicBuffer(private val denied: () -> IsoReason?) {
    private val latest = ShortArray(960)
    private var filled = 0
    private var total = 0L
    private var started = false
    @Volatile var reason: IsoReason? = null
        private set

    fun allowed(): Boolean {
        if (reason != null) return false
        val failure = try { denied() } catch (_: Exception) { IsoReason.ERROR }
        if (failure != null) stop(failure)
        return reason == null
    }

    fun start(): Boolean {
        if (!allowed()) return false
        return synchronized(this) {
            if (started || reason != null) false else { started = true; true }
        }
    }

    @Synchronized fun stop(cause: IsoReason) {
        if (reason == null) reason = cause
        latest.fill(0)
        filled = 0
    }

    fun offer(input: ShortArray, count: Int): Boolean {
        if (!allowed()) return false
        return synchronized(this) {
            if (!started || reason != null) return false
            require(count in 1..latest.size)
            input.copyInto(latest, endIndex = count)
            latest.fill(0, count)
            filled = count
            total += count
            true
        }
    }

    fun poll(out: ShortArray): MicChunk? {
        require(out.size == latest.size)
        if (!allowed()) return null
        return synchronized(this) {
            if (filled == 0 || reason != null) return null
            latest.copyInto(out)
            val chunk = MicChunk(total - filled, filled)
            latest.fill(0)
            filled = 0
            chunk
        }
    }
}

/** One explicit local foreground action. No camera, file, network, or automatic retry.
 * Caller signals pause/lock immediately, clears borrowed data and rechecks access before use. */
internal class LocalMicSource private constructor(
    private val context: Context, foreground: () -> Boolean,
    private val finished: (IsoReason, Boolean) -> Unit,
) {
    private val buffer = MicBuffer {
        when {
            !foreground() || context.getSystemService(PowerManager::class.java)?.isInteractive != true ||
                context.getSystemService(KeyguardManager::class.java)?.isKeyguardLocked != false -> IsoReason.FOREGROUND_LOST
            context.checkSelfPermission(RECORD_AUDIO) != PERMISSION_GRANTED -> IsoReason.PERMISSION_LOST
            else -> null
        }
    }

    companion object {
        fun startFromLocalAction(context: Context, foreground: () -> Boolean, finished: (IsoReason, Boolean) -> Unit): LocalMicSource {
            val source = LocalMicSource(context.applicationContext, foreground, finished)
            source.buffer.allowed() // Latch denial even if access changes before worker dispatch.
            Thread(source::run, "local-mic").start()
            return source
        }
    }

    fun poll(out: ShortArray) = buffer.poll(out)
    fun allowed() = buffer.allowed()
    fun stop() = buffer.stop(IsoReason.STOPPED)
    fun foregroundLost() = buffer.stop(IsoReason.FOREGROUND_LOST)

    @SuppressLint("MissingPermission") // MicBuffer checks the live grant before construction, start and reads.
    private fun run() {
        val token = Any()
        val samples = ShortArray(960)
        var recorder: AudioRecord? = null
        var released = true
        val acquired = microphoneGate.acquire(token)
        try {
            check(acquired && buffer.allowed())
            val channel = AudioFormat.CHANNEL_IN_MONO
            val encoding = AudioFormat.ENCODING_PCM_16BIT
            val minimum = AudioRecord.getMinBufferSize(48_000, channel, encoding)
            check(minimum > 0 && buffer.allowed())
            val audio = AudioRecord(MediaRecorder.AudioSource.MIC, 48_000, channel, encoding, maxOf(minimum, 7680))
            recorder = audio
            check(audio.state == AudioRecord.STATE_INITIALIZED && buffer.start())
            audio.startRecording()
            check(audio.recordingState == AudioRecord.RECORDSTATE_RECORDING)
            var last = SystemClock.elapsedRealtime()
            while (buffer.allowed()) {
                val count = audio.read(samples, 0, samples.size, AudioRecord.READ_NON_BLOCKING)
                val now = SystemClock.elapsedRealtime()
                check(count >= 0 && now - last < 2000)
                if (count == 0) {
                    SystemClock.sleep(10)
                } else {
                    if (!buffer.offer(samples, count)) break
                    samples.fill(0)
                    last = now
                }
            }
        } catch (_: SecurityException) {
            buffer.stop(IsoReason.PERMISSION_LOST)
        } catch (_: Exception) {
            buffer.stop(IsoReason.ERROR)
        } finally {
            buffer.stop(IsoReason.ERROR)
            samples.fill(0)
            recorder?.let { audio ->
                runCatching { audio.stop() }
                released = runCatching { audio.release() }.isSuccess
            }
            if (released && acquired) microphoneGate.release(token)
            val reason = if (released) checkNotNull(buffer.reason) else IsoReason.ERROR
            Handler(Looper.getMainLooper()).post { finished(reason, released) }
        }
    }
}
