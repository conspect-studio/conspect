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
/** At most 2 live-edge trims per steady minute (network bursts happen; a trim every few seconds is a skipping stream). */
private const val STEADY_TRIMS_MAX = 2L
/** A smaller track must not starve: at most one underrun per steady minute on the emulator. */
private const val STEADY_UNDERRUNS_MAX = 1
/** What a listener hears (lead): at most 50 ms of output silence in the steady minute, raw, every gap counted. */
private const val STEADY_SILENT_MS_MAX = 50L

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

    /**
     * Fresh probe tickets for a long play: the host appends each ticket the probe mints (every 8 s) to [file] on the
     * device, so every acquire takes one minted seconds ago, with the 60 s lifetime counted from that acquire the way
     * the engine's lease answer counts it. [fault] shapes the next acquire: "refuse" fails it once, "slow" holds it
     * 5 s. Tickets are never logged.
     */
    private class RefillLeases(private val file: java.io.File, private val base: String) : LeaseSource {
        private val used = HashSet<String>()
        val faults = ConcurrentLinkedQueue<String>()
        @Volatile var acquired = 0
        override fun acquire(): Lease {
            when (faults.poll()) {
                "refuse" -> throw studio.conspect.cast.tv.live.session.LeaseRefused(studio.conspect.cast.tv.live.session.LegFailure.Busy(503))
                "slow" -> Thread.sleep(5_000)
            }
            val started = SystemClock.elapsedRealtime()
            val q = runCatching { file.readLines() }.getOrDefault(emptyList()).map { it.substringAfter(' ') }
                .lastOrNull { it.isNotBlank() && it !in used }
                ?: throw studio.conspect.cast.tv.live.session.LeaseRefused(studio.conspect.cast.tv.live.session.LegFailure.Busy(503))
            used += q; acquired++
            // The probe's subscription lives 60 s from MINT; a ticket is at most ~10 s old here, so 48 s is a lifetime
            // the probe honours (the engine's own lease answer gives the exact figure).
            return Lease("refill-$acquired", 1, "$base?$q", "media", 48_000, started, "audio", "video")
        }
        override fun release(lease: Lease) {}
    }

    /**
     * Lead (#1070): playback renewal over >= 3 minutes, so >= 2 renewals, with fault cases in the same run:
     * the 1st renewal's first attempt is refused (the retry must make it, 0 gaps), the 2nd needs 5 s to get its lease
     * (0 gaps), and the 3rd window refuses every attempt (one gap, then recovery, counted as a renewal failure).
     * Silence is measured around each switch from the SilenceMeter (raw output gaps a listener hears).
     */
    @Test fun renewsPlaybackLeasesWithoutGaps() {
        assumeTrue(ready("renew"))
        // The host forwards each fresh ticket into the app's private files (run-as): never on the command line.
        val file = java.io.File(instrumentation.targetContext.filesDir, "moq-refill.txt")
        val leases = RefillLeases(file, base)
        val sink = imageReaderSink()
        val states = ConcurrentLinkedQueue<String>(); val stages = ConcurrentLinkedQueue<String>()
        val player = play("renew", leases, sink, true, { it.videoRendered >= 30 }, 20_000, states, stages, keep = true)
        try {
            check(player.videoRendered >= 30) { "no video: stages=${stages.joinToString("/")} states=${states.distinct()}" }
            val switches = ArrayList<String>()
            var lastSilent = player.audioSilentMs; var lastGaps = player.audioSilentGaps
            var lastReconnects = states.count { it.startsWith("Reconnecting") }
            fun window(renewal: Int, faults: List<String>, expectGap: Boolean) {
                // Silence between the previous window's end and this one's start is not this renewal's: run
                // 51873903508 charged the recovery after window 3's deliberate failure (3 redials, re-priming during
                // the wait for Live) to window 4 (267 ms in 11 gaps, splice 0, stall 0: all before m0). Reported
                // apart, and only allowed right after the failure window.
                val betweenMs = player.audioSilentMs - lastSilent; val betweenGaps = player.audioSilentGaps - lastGaps
                lastSilent = player.audioSilentMs; lastGaps = player.audioSilentGaps
                leases.faults.clear(); leases.faults.addAll(faults)
                val target = player.renewalCount + 1
                val failures0 = player.renewalFailures
                val underruns0 = player.audioUnderruns
                val stalls0 = player.audioStalls()
                val reconnects0 = states.count { it.startsWith("Reconnecting") }
                val betweenRedials = reconnects0 - lastReconnects
                val played0 = player.audioPlayedFrames
                val t0 = SystemClock.elapsedRealtime(); val m0 = System.nanoTime() / 1_000_000
                // A renewal lands within one lease life; a failed one shows as a failure plus a redial.
                while (SystemClock.elapsedRealtime() - t0 < 75_000 &&
                    player.renewalCount < target && player.renewalFailures == failures0) Thread.sleep(250)
                val playedAtSwitch = player.audioPlayedFrames
                Thread.sleep(2_000) // the switch's after-window
                val playedAfter = player.audioPlayedFrames
                // Share the exact boundary count with the next window, including time spent on reports.
                lastReconnects = states.count { it.startsWith("Reconnecting") }
                val redials = lastReconnects - reconnects0
                val silent = player.audioSilentMs - lastSilent; val gaps = player.audioSilentGaps - lastGaps
                lastSilent = player.audioSilentMs; lastGaps = player.audioSilentGaps
                val line = "n=$renewal,faults=${faults.joinToString("+").ifEmpty { "none" }},renewed=${player.renewalCount >= target}," +
                    "failed=${player.renewalFailures > failures0},silent_ms=$silent,silent_gaps=$gaps," +
                    "redials=$redials,played_frames=${playedAfter - played0},played_after_switch=${playedAfter - playedAtSwitch}," +
                    "before_window_ms=$betweenMs,before_window_gaps=$betweenGaps,before_window_redials=$betweenRedials," +
                    studio.conspect.cast.tv.live.media.splitGaps(player.audioRecentGaps(), player.switchTimes.toList(), m0, System.nanoTime() / 1_000_000)
                        .let { (sm, sn, tm, tn) -> "splice_gap_ms=$sm,splice_gaps=$sn,stall_gap_ms=$tm,stall_gaps=$tn," } +
                    player.renewalReport()
                switches += line; report("moq_renew_switch", line)
                if (gaps != 0 || betweenGaps != 0) {
                    report("moq_renew_audio", "n=$renewal,track_level_ms=${player.audioTrackLevelMs}," +
                        "underruns_before=$underruns0,underruns_after=${player.audioUnderruns}," +
                        "stalls_before=($stalls0),stalls_after=(${player.audioStalls()})")
                    player.audioEdgeEvents().forEach { report("moq_renew_edge", it) }
                }
                // Only the recovery from window 3's forced failure may be heard between windows.
                check(betweenGaps == 0 || renewal == 4) { "audible gap between renewal windows: $line" }
                check(betweenRedials == 0 || renewal == 4) { "redial between renewal windows: $line" }
                if (expectGap) {
                    check(player.renewalFailures > failures0) { "renewal failure not counted: $line" }
                } else {
                    check(player.renewalCount >= target) { "renewal did not happen: $line" }
                    check(redials == 0) { "renewal redialed: $line" }
                    check(playedAtSwitch > played0 && playedAfter > playedAtSwitch) { "playback did not advance through renewal: $line" }
                    check(gaps == 0) { "audible gap at renewal: $line" }
                }
            }
            window(1, listOf("refuse"), expectGap = false)
            window(2, listOf("slow"), expectGap = false)
            window(3, List(40) { "refuse" }, expectGap = true)
            leases.faults.clear()
            // Recovery after the failed renewal: playing again, and one more clean renewal.
            awaitTrue(20_000) { player.audioPeak > 500 && states.lastOrNull()?.startsWith("Live") == true }
            window(4, emptyList(), expectGap = false)
            player.renewalLog.forEach { report("moq_renew_log", it.replace(" ", ",")) }
            report("moq_renew", "${player.renewalReport()},leases=${leases.acquired},states=${states.map { it.substringBefore('(') }.distinct().joinToString("/")}")
            check(player.renewalCount >= 3) { "expected >= 3 renewals: ${player.renewalReport()}" }
        } finally {
            player.stop(); Thread.sleep(500); sink.close()
        }
    }

    /** Fixed probe tickets, each used once: the same single-use rule the engine enforces. */
    private class FixedLeases(urls: List<String>, private val broadcast: String) : LeaseSource {
        private val queue = ConcurrentLinkedQueue(urls)
        var acquired = 0
        override fun acquire(): Lease {
            val url = queue.poll() ?: throw studio.conspect.cast.tv.live.session.LeaseRefused(
                studio.conspect.cast.tv.live.session.LegFailure.Busy(503))
            acquired++
            return Lease("probe-$acquired", 1, url, broadcast, 60_000, SystemClock.elapsedRealtime(), "audio", "video")
        }
        override fun release(lease: Lease) {}
    }

    /** A Surface and its teardown, with a count of frames that reached the consumer. */
    private class Sink(val surface: android.view.Surface, val consumed: () -> Int, val distinct: () -> Int, val close: () -> Unit)

    /** Drained ImageReader (YUV_420_888, 4 images): luma samples prove the picture changes. */
    private fun imageReaderSink(): Sink {
        val reader = ImageReader.newInstance(320, 180, ImageFormat.YUV_420_888, 4)
        val thread = HandlerThread("probe-reader").apply { start() }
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
        }, Handler(thread.looper))
        return Sink(reader.surface, images::get, { looks.size }, { reader.close(); thread.quitSafely() })
    }

    /** The ordinary path: a SurfaceTexture consumed by GL (updateTexImage on an EGL pbuffer context), like a TextureView. */
    private fun glTextureSink(): Sink {
        val thread = HandlerThread("probe-gl").apply { start() }
        val h = Handler(thread.looper)
        val frames = java.util.concurrent.atomic.AtomicInteger()
        val ready = java.util.concurrent.CountDownLatch(1)
        var st: android.graphics.SurfaceTexture? = null
        var display: android.opengl.EGLDisplay? = null
        var ctx: android.opengl.EGLContext? = null
        var pb: android.opengl.EGLSurface? = null
        h.post {
            val d = android.opengl.EGL14.eglGetDisplay(android.opengl.EGL14.EGL_DEFAULT_DISPLAY)
            val v = IntArray(2); android.opengl.EGL14.eglInitialize(d, v, 0, v, 1)
            val cfgs = arrayOfNulls<android.opengl.EGLConfig>(1); val n = IntArray(1)
            android.opengl.EGL14.eglChooseConfig(d, intArrayOf(android.opengl.EGL14.EGL_RENDERABLE_TYPE, 4,
                android.opengl.EGL14.EGL_SURFACE_TYPE, android.opengl.EGL14.EGL_PBUFFER_BIT, android.opengl.EGL14.EGL_NONE), 0, cfgs, 0, 1, n, 0)
            val c = android.opengl.EGL14.eglCreateContext(d, cfgs[0], android.opengl.EGL14.EGL_NO_CONTEXT,
                intArrayOf(0x3098, 2, android.opengl.EGL14.EGL_NONE), 0)
            val s = android.opengl.EGL14.eglCreatePbufferSurface(d, cfgs[0], intArrayOf(0x3057, 16, 0x3056, 16, android.opengl.EGL14.EGL_NONE), 0)
            android.opengl.EGL14.eglMakeCurrent(d, s, s, c)
            val tex = IntArray(1); android.opengl.GLES20.glGenTextures(1, tex, 0)
            val t = android.graphics.SurfaceTexture(tex[0])
            t.setOnFrameAvailableListener({ runCatching { it.updateTexImage(); frames.incrementAndGet() } }, h)
            display = d; ctx = c; pb = s; st = t
            ready.countDown()
        }
        check(ready.await(5, java.util.concurrent.TimeUnit.SECONDS)) { "no GL context" }
        val surface = android.view.Surface(st)
        return Sink(surface, frames::get, { -1 }, {
            surface.release()
            h.post {
                st?.release()
                android.opengl.EGL14.eglMakeCurrent(display, android.opengl.EGL14.EGL_NO_SURFACE, android.opengl.EGL14.EGL_NO_SURFACE, android.opengl.EGL14.EGL_NO_CONTEXT)
                android.opengl.EGL14.eglDestroySurface(display, pb); android.opengl.EGL14.eglDestroyContext(display, ctx)
            }
            thread.quitSafely()
        })
    }

    /** One player on [sink] for at most [forMs]; reports every codec fault in full and returns the player. */
    private fun play(tag: String, leases: LeaseSource, sink: Sink, lowLatency: Boolean, until: (MoqReturnPlayer) -> Boolean,
            forMs: Long, states: ConcurrentLinkedQueue<String>, stages: ConcurrentLinkedQueue<String>, keep: Boolean = false,
            maxAgeZero: Boolean = false): MoqReturnPlayer {
        val faults = ConcurrentLinkedQueue<String>()
        val player = MoqReturnPlayer(leases, sink.surface, tls, { states += it.toString() },
            stage = { stages += it; report("moq_play_stage", "$tag:$it") },
            faults = { f ->
                faults += f.toString()
                android.util.Log.w("MoqProbe", "$tag codec fault: $f")
                report("moq_codec_fault", "$tag:$f")
            }, videoLowLatency = lowLatency,
            audioSubscription = if (maxAgeZero) uniffi.moq.MoqSubscription() else studio.conspect.cast.tv.live.moq.AUDIO_SUBSCRIPTION,
            videoSubscription = if (maxAgeZero) uniffi.moq.MoqSubscription() else studio.conspect.cast.tv.live.moq.VIDEO_SUBSCRIPTION)
        player.start()
        awaitTrue(forMs) { until(player) }
        val a0 = player.audioPlayedFrames
        val buffered = ArrayList<Long>()
        repeat(8) { Thread.sleep(250); player.audioBufferedMs()?.let { buffered += it } }
        val audio2s = player.audioPlayedFrames - a0
        report("moq_play_variant", "$tag:surface_frames=${sink.consumed()},rendered=${player.videoRendered}," +
            "audio_frames2s=$audio2s,audio_buffered_ms(min/med/max)=${buffered.sorted().let { if (it.isEmpty()) "none" else "${it.first()}/${it[it.size / 2]}/${it.last()}" }}," +
            "av_offset_ms=${player.avOffsetMs ?: "unmeasured"},display_echoed=${player.echoed},stages=(${player.audioStages().replace(",", ";")}),audio_au_in=${player.audioUnitsIn}," +
            "dropped=${player.videoDropped},rebuilds=${player.videoRebuilds},codec=${player.videoCodecName}," +
            "faults=${faults.size},states=${states.map { it.substringBefore('(') }.distinct().joinToString("/")}")
        if (!keep) { player.stop(); Thread.sleep(300) }
        return player
    }

    @Test fun playsProbeOutput() {
        assumeTrue(ready("play"))
        val all = checkNotNull(args.getString("moqTickets")).split(',').map { base + "?" + it }
        check(all.size >= 4) { "need 4 tickets, got ${all.size}" }
        // Diagnosis first (each a fresh ticket, all minted within the probe's 60 s lease clamp): the same stream
        // through (a) a GL-consumed SurfaceTexture, (b) the ImageReader without KEY_LOW_LATENCY. Reported, not
        // asserted: they tell a test-surface fault from a player or stream fault.
        // The second variant also subscribes with maxAge 0 (the earlier default): the before for the delay report.
        for ((tag, sinkOf, low) in listOf(Triple("gl-texture", ::glTextureSink, true), Triple("reader-nolowlat-maxage0", ::imageReaderSink, false))) {
            val sink = sinkOf()
            try {
                play(tag, FixedLeases(listOf(all[if (tag == "gl-texture") 0 else 1]), "media"), sink, low,
                    { it.videoRendered >= 90 }, 8_000, ConcurrentLinkedQueue(), ConcurrentLinkedQueue(),
                    maxAgeZero = tag.endsWith("maxage0"))
            } catch (e: Exception) { report("moq_play_variant", "$tag:error=${e.javaClass.simpleName}") } finally { sink.close() }
        }
        // The asserted run. The first lease carries a ticket the engine never issued (as an expired or revoked one):
        // the relay refuses it, and the player must take a fresh lease from the session and play.
        val leases = FixedLeases(listOf(base + "?ticket=expired-on-purpose") + all.drop(2), "media")
        val sink = imageReaderSink()
        val states = ConcurrentLinkedQueue<String>()
        val stages = ConcurrentLinkedQueue<String>()
        val player = play("asserted", leases, sink, true, { it.videoRendered >= 30 }, 20_000, states, stages, keep = true)
        try {
            check(player.videoRendered >= 30) {
                "no video: stages=${stages.joinToString("/")} states=${states.distinct()} rendered=${player.videoRendered} images=${sink.consumed()}"
            }
            val rendered0 = player.videoRendered
            val audio0 = player.audioPlayedFrames
            // Return delay on the device (receive to ear) and A/V offset, sampled every 250 ms over the 3 s.
            val buffered = ArrayList<Long>(); val av = ArrayList<Long>()
            repeat(12) {
                Thread.sleep(250)
                player.audioBufferedMs()?.let { buffered += it }
                player.avOffsetMs?.let { av += it }
            }
            fun spread(x: List<Long>) = if (x.isEmpty()) "none" else x.sorted().let { "${it.first()}/${it[it.size / 2]}/${it.last()}" }
            val dv = player.videoRendered - rendered0
            val da = player.audioPlayedFrames - audio0
            report("moq_play", "rendered=${player.videoRendered},dropped=${player.videoDropped},rate3s=$dv," +
                "audio_frames3s=$da,peak=${player.audioPeak},leases=${leases.acquired},images=${sink.consumed()}," +
                "distinct_pictures=${sink.distinct()},rebuilds=${player.videoRebuilds}," +
                "audio_decoded=${player.audioDecodedFrames},audio_dropped=${player.audioDroppedFrames}," +
                "audio_buffered_ms(min/med/max)=${spread(buffered)},av_offset_ms=${if (av.isEmpty()) "unmeasured" else spread(av)},display_echoed=${player.echoed},stages=(${player.audioStages().replace(",", ";")})," +
                "audio_au_in=${player.audioUnitsIn},audio_au_admitted=${player.audioUnitsAdmitted},audio_au_refused=${player.audioUnitsRefused}," +
                "states=${states.map { it.substringBefore('(') }.distinct().joinToString("/")}")
            check(dv >= 45) { "video not advancing: $dv frames in 3 s" }
            check(da >= 48_000 * 2) { "audio not advancing: $da frames in 3 s" }
            check(player.audioPeak > 500) { "audio silent: peak ${player.audioPeak}" }
            check(sink.distinct() >= 10) { "picture not changing: ${sink.distinct()} distinct" }
            check(leases.acquired >= 2 && states.any { it.startsWith("Reconnecting") }) {
                "the refused first ticket was not redialled with a fresh lease: ${states.distinct()}"
            }
            // Steady state, join excluded: 60 s of listening. Steady trimming is audible skipping (worse than delay)
            // and a clock-drift sign; underruns are what a too-small track buffer costs. Both reported with the delay.
            val trims0 = player.audioTrimEvents; val under0 = player.audioUnderruns
            val silent0 = player.audioSilentMs; val gaps0 = player.audioSilentGaps; val stalls0 = player.audioStalls()
            val steadyBuf = ArrayList<Long>()
            repeat(120) { Thread.sleep(500); player.audioBufferedMs()?.let { steadyBuf += it } }
            val trims = player.audioTrimEvents - trims0; val under = player.audioUnderruns - under0
            val silent = player.audioSilentMs - silent0; val gaps = player.audioSilentGaps - gaps0
            // underruns: the raw AudioTrack count (never the gate's de-duplicated one). stalls: how late the audio
            // thread ran, since start (before=at the window start), stated beside the result, never a relaxation.
            // Delay and gaps together (lead): the median audible delay (buffered audio) first, then every gap.
            val delayMed = steadyBuf.sorted().getOrNull(steadyBuf.size / 2)
            report("moq_play_steady", "secs=60,delay_ms=$delayMed,track_level_ms=${player.audioTrackLevelMs},trims=$trims,underruns_raw=$under,silent_ms=$silent,silent_gaps=$gaps," +
                "audio_thread_stalls=(before:${stalls0.replace(";", "/")};after:${player.audioStalls().replace(";", "/")}),audio_buffered_ms(min/med/max)=${spread(steadyBuf)}," +
                "target_ms=${player.audioEdgeTargetMs},rate=(${player.audioRateCounts().replace(",", ";")})," +
                "implausible_ahead=${player.audioImplausibleAhead},${player.renewalReport()}," +
                "stages=(${player.audioStages().replace(",", ";")})")
            // Each trim / underrun with its time, ahead, target and lateness ("stalled" = the thread ran > 50 ms late).
            player.audioEdgeEvents().forEach { report("moq_play_edge", it.replace(" ", ",")) }
            check(trims <= STEADY_TRIMS_MAX) { "steady trimming: $trims live-edge trims in 60 s (limit $STEADY_TRIMS_MAX)" }
            check(under <= STEADY_UNDERRUNS_MAX) { "track underruns: $under raw in 60 s (limit $STEADY_UNDERRUNS_MAX)" }
            check(silent <= STEADY_SILENT_MS_MAX) { "output silence: $silent ms in $gaps gaps in 60 s (limit $STEADY_SILENT_MS_MAX ms)" }
        } finally {
            player.stop()
            Thread.sleep(500)
            sink.close()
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
            // Everything before Live is dropped by design (the encoder runs while the leg dials). Once live on a
            // healthy link, nothing may be lost: count from here.
            val offlineAtLive = publisher.droppedOffline
            val encDroppedAtLive = video.dropped
            // The encoder's own timing, a second at a time: worst input-to-output latency and busy refusals.
            video.takeEncodeMaxMs()
            val perSecond = ArrayList<String>()
            val busyPerSecond = ArrayList<Long>()
            val busyAtLive = video.droppedBusy
            var busy0 = video.droppedBusy
            repeat(8) {
                Thread.sleep(1_000)
                val busy = video.droppedBusy - busy0
                perSecond += "${video.takeEncodeMaxMs()}ms/$busy"
                busyPerSecond += busy
                busy0 = video.droppedBusy
            }
            val lostLive = publisher.droppedWrite + (publisher.droppedOffline - offlineAtLive)
            val encLostLive = video.dropped - encDroppedAtLive
            report("moq_publish", "video_sent=${publisher.sentVideo},audio_sent=${publisher.sentAudio}," +
                "encoded=${video.frames},enc_dropped=${video.dropped},dropped_before_live=$offlineAtLive," +
                "dropped_while_live=$lostLive,enc_dropped_while_live=$encLostLive," +
                "held_before_key=${publisher.droppedBeforeKey},legs_on_key=${publisher.legsStartingOnKey}," +
                "enc_busy=${video.droppedBusy},encoder=${video.encoderName},encode_max_ms/busy_per_s=${perSecond.joinToString(" ")}," +
                "views=${views.map { it.substringBefore('(') }.distinct().joinToString("/")}")
            check(publisher.sentVideo >= 150) { "too few video frames ${publisher.sentVideo}" }
            check(publisher.sentAudio >= 300) { "too few audio frames ${publisher.sentAudio}" }
            check(lostLive == 0L) { "units lost on a healthy live link: $lostLive" }
            check(publisher.legsStartingOnKey >= 1) { "no leg started on a keyframe" }
            // Ours vs the machine's. Frames the encoder could not take (no free input) are a shared-CI software
            // encoder stalling; every other encoder drop (bad timestamp, wrong shape) is our fault and must be 0.
            // A stall may cost frames in at most one second of the eight and at most a third of a second's frames
            // in total; an encoder that is really too slow (or a regression that starves it) busies several seconds.
            val busyLive = video.droppedBusy - busyAtLive
            check(encLostLive - busyLive == 0L) { "encoder dropped ${encLostLive - busyLive} frames for a reason of ours" }
            check(busyPerSecond.count { it > 0 } <= 1 && busyLive <= cfg.fps / 3) {
                "encoder busy while live: $busyLive frames over ${busyPerSecond.count { it > 0 }} s (${perSecond.joinToString(" ")})"
            }
        } finally {
            stop.set(true); feeder.join(2_000)
            publisher.stop()
            Thread.sleep(1_500) // let the broadcast finish so the probe prints its summary
            video.release(); audio.release()
        }
    }

    /** Moving bars: luma changes every frame so a decoder and ffprobe see real motion, not a still. */
    /** Moving bars, written a row at a time (a per-pixel put ran the feeder at about 6 fps on the emulator). */
    private fun fillTestPattern(planes: Array<android.media.Image.Plane>, cfg: LiveVideoConfig, frame: Int) {
        val y = planes[0]
        val row = ByteArray(if (y.pixelStride == 1) cfg.width else (cfg.width - 1) * y.pixelStride + 1)
        for (col in 0 until cfg.width) row[col * y.pixelStride] = (((col + frame * 4) / 40 % 2) * 160 + 40).toByte()
        val yb = y.buffer
        for (r in 0 until cfg.height) { yb.position(r * y.rowStride); yb.put(row, 0, minOf(row.size, yb.remaining())) }
        for (i in 1..2) {
            val p = planes[i]
            val c = ByteArray((cfg.width / 2 - 1) * p.pixelStride + 1)
            for (col in 0 until cfg.width / 2) c[col * p.pixelStride] = (if (i == 1) 90 else 200).toByte()
            val b = p.buffer
            // Semi-planar layouts interleave U and V in one buffer: write only this plane's samples.
            if (p.pixelStride == 1) for (r in 0 until cfg.height / 2) { b.position(r * p.rowStride); b.put(c, 0, minOf(c.size, b.remaining())) }
            else for (r in 0 until cfg.height / 2) for (col in 0 until cfg.width / 2) {
                val idx = r * p.rowStride + col * p.pixelStride
                if (idx < b.limit()) b.put(idx, c[col * p.pixelStride])
            }
            b.rewind()
        }
        yb.rewind()
    }
}
