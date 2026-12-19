package studio.conspect.cast.tv.iso

import android.media.Image
import android.media.AudioManager
import android.media.MediaRecorder
import android.os.Bundle
import android.os.SystemClock
import androidx.test.platform.app.InstrumentationRegistry
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.IsoResult
import studio.conspect.cast.tv.iso.camera.LocalIsoRecorder
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference

/** Reverse order: decode the finalized private clip while the original camera still feeds the YUV consumer. */
internal class IsoReverseProof(private val isoMic: Boolean) {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val callbacks = AtomicInteger()
    private val both = AtomicInteger()
    private val sustained = CountDownLatch(1)
    private lateinit var original: ByteArray
    private lateinit var decoded: String
    @Volatile private var measuring = false

    // The consumer thread alone writes these fields. Publish one immutable observation through the latch.
    private var count = 0
    private var firstSensor = 0L
    private var firstWall = 0L
    private var lastSensor = 0L
    private var lastWall = 0L
    private lateinit var evidence: String

    fun accept(image: Image) {
        if (callbacks.get() == 0) both.incrementAndGet()
        if (!measuring || sustained.count == 0L) return
        val sensor = image.timestamp
        val wall = SystemClock.elapsedRealtimeNanos()
        check(sensor > lastSensor)
        if (count == 0) {
            firstSensor = sensor
            firstWall = wall
        } else {
            // Reject a brief burst at either end of a stalled stream.
            check(sensor - lastSensor <= 1_000_000_000L && wall - lastWall <= 1_000_000_000L)
        }
        // Require actual non-black luma, not just callbacks or a queued surface. Never retain sample data.
        val y = image.planes.first()
        val buffer = y.buffer
        check((1..7).any { row -> (1..7).any { column ->
            val offset = (image.height * row / 8) * y.rowStride + (image.width * column / 8) * y.pixelStride
            (buffer.get(offset).toInt() and 255) > 32
        } })
        lastSensor = sensor
        lastWall = wall
        count++
        val sensorUs = (sensor - firstSensor) / 1000
        val wallUs = (wall - firstWall) / 1000
        if (count >= 20 && minOf(sensorUs, wallUs) >= 3_000_000) {
            evidence = "${both.get()},$count,$sensorUs,$wallUs,stable,closed"
            sustained.countDown()
        }
    }

    private fun stage(name: String) = instrumentation.sendStatus(2, Bundle().apply { putString("iso_stage", name) })

    // Disposable API 36 AVD only. No host sound, samples, session IDs or device names.
    private fun checkMic(active: Boolean) {
        if (!isoMic) return
        val audio = checkNotNull(instrumentation.targetContext.getSystemService(AudioManager::class.java))
        val configs = audio.activeRecordingConfigurations
        if (active) check(configs.single().clientAudioSource == MediaRecorder.AudioSource.MIC)
        else check(configs.isEmpty())
    }

    fun stopIso(recorder: LocalIsoRecorder, file: File, decode: (File) -> String) {
        checkMic(true)
        if (isoMic) stage("reverse-mic-active")
        stage("reverse-finalize")
        val ready = CountDownLatch(1)
        val result = AtomicReference<IsoResult>()
        var requested = false
        instrumentation.runOnMainSync {
            requested = recorder.stopIsoKeepingLive {
                callbacks.incrementAndGet()
                result.set(it)
                ready.countDown()
            }
        }
        check(requested && ready.await(30, SECONDS))
        val final = result.get()
        check(final.reason == IsoReason.STOPPED && final.finalized && final.releaseConfirmed && final.output == file)
        stage("reverse-decode")
        original = digest(file)
        decoded = decode(file) + if (isoMic) final.workerSpan() else ""
        checkMic(false)
        if (isoMic) stage("reverse-mic-idle")
        stage("reverse-live")
        measuring = true
        check(sustained.await(15, SECONDS))
        checkMic(false)
        check(original.contentEquals(digest(file)))
        stage("reverse-stop")
    }

    fun verify(file: File): String {
        check(callbacks.get() == 1 && original.contentEquals(digest(file)))
        instrumentation.sendStatus(2, Bundle().apply { putString("iso_reverse", evidence) })
        return decoded
    }

    private fun digest(file: File): ByteArray {
        val sha = MessageDigest.getInstance("SHA-256")
        file.inputStream().use { stream ->
            val chunk = ByteArray(64 * 1024)
            while (true) {
                val size = stream.read(chunk)
                if (size < 0) break
                sha.update(chunk, 0, size)
            }
        }
        return sha.digest()
    }
}
