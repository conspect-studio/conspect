package studio.conspect.cast.tv.live

import android.graphics.ImageFormat
import android.media.ImageReader
import android.os.Handler
import android.os.HandlerThread
import android.os.Bundle
import android.os.SystemClock
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import studio.conspect.cast.tv.live.media.EncodedUnit
import studio.conspect.cast.tv.live.media.LiveAudioEncoder
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.media.LiveVideoEncoder
import studio.conspect.cast.tv.live.media.awaitTrue
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.moq.MoqReturnPlayer
import studio.conspect.cast.tv.live.moq.MoqTls
import studio.conspect.cast.tv.live.session.Lease
import studio.conspect.cast.tv.live.session.LeaseSource
import studio.conspect.cast.tv.live.session.LegState
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.PI
import kotlin.math.sin

/**
 * #1070 MoQ against the engine's CI probe (moq-ingest `examples/moq_interop.rs`) on the same runner, reached at
 * 10.0.2.2. Synthetic media only (generated YUV and a tone): no camera, microphone, account or production engine.
 * Arguments come from ci_moq_probe.py: `moqProbe=ci-avd`, `moqPort`, `moqFingerprint`, `moqTickets` (comma list of
 * subscribe query strings), `moqMode=play|publish`.
 */
@RunWith(AndroidJUnit4::class)
class MoqProbeInstrumentedTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val args: Bundle = InstrumentationRegistry.getArguments()

    private fun report(key: String, value: String) =
        instrumentation.sendStatus(2, Bundle().apply { putString(key, value) })

    private fun ready(mode: String): Boolean =
        args.getString("moqProbe") == "ci-avd" && args.getString("moqMode") == mode

    private val tls get() = MoqTls(listOf(checkNotNull(args.getString("moqFingerprint"))))
    private val base get() = "https://10.0.2.2:${checkNotNull(args.getString("moqPort")).toInt()}/moq/"

    /** Fixed probe tickets, each used once: the same single-use rule the engine enforces. */
    private class FixedLeases(urls: List<String>, private val broadcast: String) : LeaseSource {
        private val queue = ConcurrentLinkedQueue(urls)
        var acquired = 0
        override fun acquire(): Lease {
            val url = queue.poll() ?: throw studio.conspect.cast.tv.live.session.LeaseRefused(
                studio.conspect.cast.tv.live.session.LegFailure.Capacity(503))
            acquired++
            return Lease("probe-$acquired", 1, url, broadcast, 60_000, SystemClock.elapsedRealtime(), "audio", "video")
        }
        override fun release(lease: Lease) {}
    }

    @Test fun playsProbeOutput() {
        assumeTrue(ready("play"))
        // The first lease carries a ticket the engine never issued (as an expired or revoked one): the relay refuses
        // it, and the player must take a fresh lease from the session and play, not hold for re-authorisation.
        val tickets = listOf(base + "?ticket=expired-on-purpose") +
            checkNotNull(args.getString("moqTickets")).split(',').map { base + "?" + it }
        val leases = FixedLeases(tickets, "media")
        // A drained ImageReader: a SurfaceTexture nobody consumes would stall the decoder. Luma samples of each
        // image prove the picture changes, not only that buffers move.
        val reader = ImageReader.newInstance(320, 180, ImageFormat.YUV_420_888, 4)
        val readerThread = HandlerThread("probe-reader").apply { start() }
        val looks = java.util.Collections.synchronizedSet(HashSet<Int>())
        val images = java.util.concurrent.atomic.AtomicInteger()
        reader.setOnImageAvailableListener({ r ->
            r.acquireLatestImage()?.use { img ->
                images.incrementAndGet()
                val y = img.planes[0]
                var h = 0
                for (i in 0 until 64) h = h * 31 + y.buffer.get((i * 997) % y.buffer.limit())
                looks += h
            }
        }, Handler(readerThread.looper))
        val surface = reader.surface
        val states = ConcurrentLinkedQueue<String>()
        val stages = ConcurrentLinkedQueue<String>()
        val player = MoqReturnPlayer(leases, surface, tls, { states += it.toString() },
            stage = { stages += it; report("moq_play_stage", it) })
        player.start()
        try {
            check(awaitTrue(20_000) { player.videoRendered >= 30 }) {
                "no video: stages=${stages.joinToString("/")} states=${states.distinct()} rendered=${player.videoRendered} images=${images.get()}"
            }
            val rendered0 = player.videoRendered
            val audio0 = player.audioPlayedFrames
            Thread.sleep(3_000)
            val dv = player.videoRendered - rendered0
            val da = player.audioPlayedFrames - audio0
            report("moq_play", "rendered=${player.videoRendered},dropped=${player.videoDropped},rate3s=$dv," +
                "audio_frames3s=$da,peak=${player.audioPeak},leases=${leases.acquired},images=${images.get()},distinct_pictures=${looks.size}," +
                "states=${states.map { it.substringBefore('(') }.distinct().joinToString("/")}")
            check(dv >= 45) { "video not advancing: $dv frames in 3 s" }
            check(da >= 48_000 * 2) { "audio not advancing: $da frames in 3 s" }
            check(player.audioPeak > 500) { "audio silent: peak ${player.audioPeak}" }
            check(looks.size >= 10) { "picture not changing: ${looks.size} distinct" }
            check(leases.acquired >= 2 && states.any { it.startsWith("Reconnecting") }) {
                "the refused first ticket was not redialled with a fresh lease: ${states.distinct()}"
            }
        } finally {
            player.stop()
            Thread.sleep(500)
            reader.close(); readerThread.quitSafely()
        }
    }

    @Test fun publishesToProbe() {
        assumeTrue(ready("publish"))
        val cfg = LiveVideoConfig(640, 360, 30, 1_000_000)
        val origin = System.nanoTime()
        var lastVideo = -1L
        lateinit var publisher: MoqPublisher
        val video = LiveVideoEncoder(cfg, { ns -> ((ns - origin) / 1_000).takeIf { it > lastVideo }?.also { lastVideo = it } },
            { u: EncodedUnit -> publisher.video(u) }, { e -> report("moq_error", e.javaClass.simpleName) })
        val audio = LiveAudioEncoder(64_000, { u -> publisher.audio(u) }, {}, { e -> report("moq_error", e.javaClass.simpleName) })
        val views = ConcurrentLinkedQueue<String>()
        val live = AtomicBoolean(false)
        publisher = MoqPublisher(FixedLeases(listOf("$base?probe-publish=1"), "android-probe"), tls,
            wantVideo = true, wantAudio = true, videoHint = 640 to 360, audioConfig = { audio.asc }, quality = null,
            requestKeyframe = video::requestKeyframe, applyQuality = {}, stage = { report("moq_publish_stage", it) }, onView = { v ->
                views += v.leg.toString(); live.set(v.leg is LegState.Live)
            })
        publisher.start()
        val stop = AtomicBoolean(false)
        val feeder = Thread {
            var frame = 0
            var sample = 0L
            val start = System.nanoTime()
            while (!stop.get()) {
                val ts = start + frame * 33_333_333L
                video.offerFilled(ts, { !stop.get() }) { planes -> fillTestPattern(planes, cfg, frame) }
                // 48 kHz tone, 1024-sample blocks, stamped on the same clock as video.
                while (sample * 1_000_000_000L / 48_000 <= (frame + 1) * 33_333_333L) {
                    val block = ShortArray(1024) { i -> (8000 * sin(2 * PI * 440 * (sample + i) / 48_000)).toInt().toShort() }
                    audio.push(block, (start - origin) / 1_000 + sample * 1_000_000L / 48_000)
                    sample += 1024
                }
                frame++
                val next = start + frame * 33_333_333L
                val wait = (next - System.nanoTime()) / 1_000_000
                if (wait > 0) Thread.sleep(wait)
            }
        }.apply { start() }
        try {
            check(awaitTrue(20_000) { live.get() }) { "publisher never live: ${views.distinct()}" }
            Thread.sleep(8_000)
            report("moq_publish", "video_sent=${publisher.sentVideo},audio_sent=${publisher.sentAudio}," +
                "encoded=${video.frames},enc_dropped=${video.dropped},dropped=${publisher.droppedUnits}," +
                "views=${views.map { it.substringBefore('(') }.distinct().joinToString("/")}")
            check(publisher.sentVideo >= 150) { "too few video frames ${publisher.sentVideo}" }
            check(publisher.sentAudio >= 300) { "too few audio frames ${publisher.sentAudio}" }
        } finally {
            stop.set(true); feeder.join(2_000)
            publisher.stop()
            Thread.sleep(1_500) // let the broadcast finish so the probe prints its summary
            video.release(); audio.release()
        }
    }

    /** Moving bars: luma changes every frame so a decoder and ffprobe see real motion, not a still. */
    private fun fillTestPattern(planes: Array<android.media.Image.Plane>, cfg: LiveVideoConfig, frame: Int) {
        val y = planes[0]
        for (row in 0 until cfg.height) for (col in 0 until cfg.width) {
            y.buffer.put(row * y.rowStride + col * y.pixelStride, (((col + frame * 4) / 40 % 2) * 160 + 40).toByte())
        }
        for (i in 1..2) {
            val p = planes[i]
            for (row in 0 until cfg.height / 2) for (col in 0 until cfg.width / 2) {
                p.buffer.put(row * p.rowStride + col * p.pixelStride, (if (i == 1) 90 else 200).toByte())
            }
        }
    }
}
