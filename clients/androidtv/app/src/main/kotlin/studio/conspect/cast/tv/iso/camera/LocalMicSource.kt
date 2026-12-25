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

/** Ordered private branch, confined to the MicBuffer monitor. Never overwrite unread ISO audio. */
private class IsoPcmQueue {
    private val slots = Array(64) { ShortArray(960) }
    private val counts = IntArray(slots.size)
    private var head = 0
    private var size = 0
    private var first = 0L

    fun append(input: ShortArray, count: Int): Boolean {
        if (size == slots.size) return false
        val tail = (head + size) % slots.size
        input.copyInto(slots[tail], endIndex = count)
        counts[tail] = count
        size++
        return true
    }

    fun poll(out: ShortArray): MicChunk? {
        if (size == 0) return null
        val chunk = MicChunk(first, counts[head])
        slots[head].copyInto(out)
        slots[head].fill(0)
        first += chunk.count
        head = (head + 1) % slots.size
        size--
        return chunk
    }

    fun clear() {
        slots.forEach { it.fill(0) }
        size = 0
    }
}

/** Latest live chunk and optional ordered ISO queue, mono signed PCM16 at 48 kHz.
 * No downstream callbacks or waiting for queue space on the audio thread. */
internal class MicBuffer(withIso: Boolean = false, withLive: Boolean = true,
    private val elapsed: () -> Long = { System.nanoTime() / 1_000_000L }, private val denied: () -> IsoReason?) {
    init { require(withIso || withLive) }
    private var iso = if (withIso) IsoPcmQueue() else null
    private var live = withLive
    @Volatile var isoReason: IsoReason? = null
        private set
    private val latest = ShortArray(960)
    private var filled = 0
    private var offeredAt = 0L
    private var total = 0L
    private var sealedAt: Long? = null
    // Read each admitted chunk once, but retire destination levels independently.
    private class Meter {
        private var windowStart = 0L
        private var peakAt = 0L
        private var peak = -1
        fun clear() { peak = -1 }
        fun read(now: Long) = peak.takeIf { it >= 0 && now - peakAt in 0..1000L }
        fun add(value: Int, now: Long) {
            if (peak < 0 || now - windowStart !in 0 until 200L) {
                windowStart = now
                peak = value
            } else peak = maxOf(peak, value)
            peakAt = now
        }
    }
    private val recordingLevel = Meter()
    private val secondaryLevel = Meter()
    private var started = false
    private var terminalOverflow = false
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
        clearLive()
        clearIso(cause)
    }

    private fun clearLive() {
        live = false
        secondaryLevel.clear()
        latest.fill(0)
        filled = 0
    }

    private fun clearIso(cause: IsoReason) {
        val queue = iso ?: return
        recordingLevel.clear()
        queue.clear()
        iso = null
        isoReason = cause
    }

    @Synchronized fun stopLive() {
        clearLive()
        if (iso == null) stop(IsoReason.STOPPED)
        else if (sealedAt != null && reason == null) reason = IsoReason.STOPPED
    }

    /** Clean local ISO Stop: freeze admission, not the reader. The monitor orders this
     * boundary against offer. Neither queue draining nor codec work delays sensor shutdown. */
    @Synchronized fun sealIso(): Long? {
        if (iso == null || !started) return null
        if (sealedAt == null) sealedAt = total
        recordingLevel.clear()
        if (!live && reason == null) reason = IsoReason.STOPPED
        return sealedAt
    }

    @Synchronized fun captureEnded() {
        // A clean seal may still have bounded, already admitted samples to encode.
        if (reason == null) stop(IsoReason.ERROR)
    }

    @Synchronized fun stopIso() {
        clearIso(IsoReason.STOPPED)
        if (!live) stop(IsoReason.STOPPED)
    }

    fun liveAllowed() = allowed() && synchronized(this) { live }

    // Only the overflow that ended capture qualifies. A later sensor error while
    // live audio survives a queue overflow is a separate, terminal failure.
    @Synchronized fun releasedAfterOverflow(cause: IsoReason, released: Boolean) =
        terminalOverflow && released && cause == IsoReason.ERROR

    fun isoAllowed(): Boolean {
        val failure = try { denied() } catch (_: Exception) { IsoReason.ERROR }
        if (failure != null) stop(failure)
        return synchronized(this) { iso != null && (reason == null || (reason == IsoReason.STOPPED && sealedAt != null)) }
    }

    fun pollIso(out: ShortArray): MicChunk? {
        require(out.size == latest.size)
        if (!isoAllowed()) return null
        return synchronized(this) { iso?.poll(out) }
    }

    fun isoPeak(now: Long) = if (allowed()) synchronized(this) { recordingLevel.read(now) } else null
    fun livePeak(now: Long) = if (allowed()) synchronized(this) { secondaryLevel.read(now) } else null

    fun offer(input: ShortArray, count: Int, now: Long = elapsed()): Boolean {
        if (!allowed()) return false
        return synchronized(this) {
            if (!started || reason != null) return false
            require(count in 1..latest.size)
            var level = 0
            for (index in 0 until count) level = maxOf(level, kotlin.math.abs(input[index].toInt()))
            val queue = iso
            if (sealedAt == null && queue != null) {
                if (queue.append(input, count)) recordingLevel.add(level, now)
                else {
                    clearIso(IsoReason.ERROR)
                    if (!live) {
                        terminalOverflow = true
                        stop(IsoReason.ERROR)
                        return false
                    }
                }
            }
            if (live) {
                offeredAt = now
                secondaryLevel.add(level, now)
                input.copyInto(latest, endIndex = count)
                latest.fill(0, count)
                filled = count
            }
            total += count
            true
        }
    }

    fun poll(out: ShortArray): MicChunk? {
        require(out.size == latest.size)
        if (!allowed()) return null
        return synchronized(this) {
            if (!live || filled == 0 || reason != null) return null
            // A stalled producer can leave one old chunk even after the meter expires.
            // Drop only that slot. Preserve the ISO queue and the live sample-index gap.
            if (elapsed() - offeredAt !in 0..1000L) {
                latest.fill(0)
                filled = 0
                secondaryLevel.clear()
                return null
            }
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
    private val context: Context, foreground: () -> Boolean, withIso: Boolean, withLive: Boolean,
    private val finished: (IsoReason, Boolean) -> Unit,
) {
    private val buffer = MicBuffer(withIso, withLive, SystemClock::elapsedRealtime) {
        when {
            // The combined owner may include audio access in its foreground predicate.
            context.checkSelfPermission(RECORD_AUDIO) != PERMISSION_GRANTED -> IsoReason.PERMISSION_LOST
            !foreground() || context.getSystemService(PowerManager::class.java)?.isInteractive != true ||
                context.getSystemService(KeyguardManager::class.java)?.isKeyguardLocked != false -> IsoReason.FOREGROUND_LOST
            else -> null
        }
    }

    companion object {
        fun startFromLocalAction(context: Context, foreground: () -> Boolean, finished: (IsoReason, Boolean) -> Unit) =
            launch(context, foreground, withIso = false, withLive = true, finished = finished)

        /** Only after two explicit microphone choices in the same local action. No late attachment. */
        fun startBothFromLocalAction(context: Context, foreground: () -> Boolean, finished: (IsoReason, Boolean) -> Unit) =
            launch(context, foreground, withIso = true, withLive = true, finished = finished)

        fun startRecordingFromLocalAction(context: Context, foreground: () -> Boolean, finished: (IsoReason, Boolean) -> Unit) =
            launch(context, foreground, withIso = true, withLive = false, finished = finished)

        private fun launch(context: Context, foreground: () -> Boolean, withIso: Boolean, withLive: Boolean,
            finished: (IsoReason, Boolean) -> Unit): LocalMicSource {
            val source = LocalMicSource(context.applicationContext, foreground, withIso, withLive, finished)
            source.buffer.allowed() // Latch denial even if access changes before worker dispatch.
            Thread({ android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_AUDIO); source.run() }, "local-mic").start()
            return source
        }
    }

    @Volatile var startElapsedNs = 0L
        private set

    fun poll(out: ShortArray) = buffer.poll(out)
    fun allowed() = buffer.liveAllowed()
    fun stopLive() = buffer.stopLive()
    fun pollIso(out: ShortArray) = buffer.pollIso(out)
    fun isoPeak() = buffer.isoPeak(SystemClock.elapsedRealtime())
    fun livePeak() = buffer.livePeak(SystemClock.elapsedRealtime())
    fun isoAllowed() = buffer.isoAllowed()
    fun releasedAfterOverflow(cause: IsoReason, released: Boolean) = buffer.releasedAfterOverflow(cause, released)
    val isoReason get() = buffer.isoReason
    fun sealIso() = buffer.sealIso()
    fun stopIso() = buffer.stopIso()
    fun stop() = buffer.stop(IsoReason.STOPPED)
    fun permissionLost() = buffer.stop(IsoReason.PERMISSION_LOST)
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
            startElapsedNs = SystemClock.elapsedRealtimeNanos()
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
                    if (!buffer.offer(samples, count, now)) break
                    samples.fill(0)
                    last = now
                }
            }
        } catch (_: SecurityException) {
            buffer.stop(IsoReason.PERMISSION_LOST)
        } catch (_: Exception) {
            buffer.stop(IsoReason.ERROR)
        } finally {
            buffer.captureEnded()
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
