package studio.conspect.cast.tv.live

import android.content.Intent
import android.os.Bundle
import android.os.SystemClock
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.media.LiveVideoEncoder
import studio.conspect.cast.tv.live.media.PublishClock
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.moq.MoqTls
import studio.conspect.cast.tv.live.service.AudioSource
import studio.conspect.cast.tv.live.service.LiveIntent
import studio.conspect.cast.tv.live.service.LiveRig
import studio.conspect.cast.tv.live.service.LiveService
import studio.conspect.cast.tv.live.service.VideoSource
import studio.conspect.cast.tv.live.session.EnginePublishLeases
import studio.conspect.cast.tv.live.session.HttpsEngineHttp
import studio.conspect.cast.tv.live.session.Lease
import studio.conspect.cast.tv.live.session.LeaseSource
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.PI
import kotlin.math.sin

/**
 * #1070 owner decision on the emulator: the real [LiveService] (foreground, camera|microphone|mediaPlayback) publishes
 * synthetic media to the CI probe while ci_moq_probe.py drives the device through lock, Home, rotation, Doze
 * (`deviceidle force-idle`), network loss, a thermal override and the call audio mode. The test only starts the
 * service and then reports once a second; it never stops on a device event. The receiver (the probe's PUBLISH-SUMMARY
 * and its per-second log) is the evidence. Emulator only: physical phones and OEM battery managers are unproven.
 */
@RunWith(AndroidJUnit4::class)
class LiveServiceBackgroundTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val args: Bundle = InstrumentationRegistry.getArguments()

    private fun report(key: String, value: String) = instrumentation.sendStatus(2, Bundle().apply { putString(key, value) })

    /** One ticket-free publish lease per dial: the probe accepts `probe-publish=1` repeatedly, so redials work. */
    private class ProbeLeases(private val url: String) : LeaseSource {
        var acquired = 0
        override fun acquire(): Lease { acquired++; return Lease("bg-$acquired", 1, url, "android-bg", 60_000, SystemClock.elapsedRealtime(), "audio", "video") }
        override fun release(lease: Lease) {}
    }

    private class Pattern : VideoSource {
        override val domain = PublishClock.Domain.MONOTONIC
        private val stop = AtomicBoolean()
        private var t: Thread? = null
        override fun start(encoder: studio.conspect.cast.tv.live.media.FrameSink, cfg: LiveVideoConfig, failed: (Exception) -> Unit) {
            stop.set(false)
            t = Thread {
                var frame = 0
                val period = 1_000_000_000L / cfg.fps
                val start = System.nanoTime()
                while (!stop.get()) {
                    encoder.offerFilled(start + frame * period, { !stop.get() }, studio.conspect.cast.tv.live.media.FrameBudget.forRate(cfg.fps)) { planes ->
                        val y = planes[0]; val b = y.buffer
                        for (row in 0 until cfg.height step 8) for (col in 0 until cfg.width step 8) {
                            val i = row * y.rowStride + col * y.pixelStride
                            if (i < b.limit()) b.put(i, ((row + col + frame * 4) and 0xff).toByte())
                        }
                    }
                    frame++
                    val wait = (start + frame * period - System.nanoTime()) / 1_000_000
                    if (wait > 0) Thread.sleep(wait)
                }
            }.apply { isDaemon = true; start() }
        }
        override fun stop() { stop.set(true); t?.join(1_000) }
    }

    private class Tone : AudioSource {
        private val stop = AtomicBoolean()
        private var t: Thread? = null
        override fun start(sink: (ShortArray, Long) -> Unit, failed: (Exception) -> Unit) {
            stop.set(false)
            t = Thread {
                // As the real mic reader: audio priority (LocalMicSource).
                android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_AUDIO)
                var sample = 0L
                val start = System.nanoTime()
                while (!stop.get()) {
                    val block = ShortArray(1024) { i -> (8000 * sin(2 * PI * 440 * (sample + i) / 48_000)).toInt().toShort() }
                    sink(block, start + sample * 1_000_000_000L / 48_000)
                    sample += 1024
                    val wait = (start + sample * 1_000_000_000L / 48_000 - System.nanoTime()) / 1_000_000
                    if (wait > 0) Thread.sleep(wait)
                }
            }.apply { isDaemon = true; start() }
        }
        override fun stop() { stop.set(true); t?.join(1_000) }
    }

    @Test fun keepsPublishingThroughDeviceEvents() {
        val mode = args.getString("moqMode")
        assumeTrue(args.getString("moqProbe") == "ci-avd" && mode in setOf("background", "start-only"))
        // start-only: go live and leave it running, for the script's process-kill check.
        val seconds = if (mode != "background") 10 else checkNotNull(args.getString("moqSeconds")).toInt()
        val tls = MoqTls(listOf(checkNotNull(args.getString("moqFingerprint"))))
        // moqReceiver=<https base>: the real moq-ingest receiver and the app's real lease client for every (re)dial,
        // trusting only the receiver's pinned test certificate. Otherwise the probe with its fixed URL.
        val receiver = args.getString("moqReceiver")
        val leases: LeaseSource = if (receiver != null) {
            EnginePublishLeases(HttpsEngineHttp(PinnedTls.factory(checkNotNull(args.getString("moqFingerprint")))),
                receiver, checkNotNull(args.getString("moqSource")), { checkNotNull(args.getString("moqToken")) },
                 SystemClock::elapsedRealtime)
        } else ProbeLeases("https://10.0.2.2:${checkNotNull(args.getString("moqPort")).toInt()}/moq/?probe-publish=1")
        var publisher: MoqPublisher? = null
        var rig: LiveRig? = null
        var lastShown = ""
        LiveService.rigFactory = { _, _, changed ->
            LiveRig(Pattern(), Tone(), LiveVideoConfig(640, 360, 30, 1_000_000), { v, a, asc, key, onView, spec ->
                MoqPublisher(leases, tls, wantVideo = v, wantAudio = a, videoHint = 640 to 360, videoFormat = spec.format, videoConfig = spec.videoConfig, currentSize = spec.currentSize, audioConfig = asc,
                    quality = null, requestKeyframe = key, applyQuality = {}, onView = { pv ->
                        onView(pv)
                        // What the live screen would say, with the device wall clock: the host times each event to
                        // the state change (lead: "Sending" must end within 2 s of a dead link).
                        val shown = "${pv.leg.javaClass.simpleName},sending=${pv.sending}"
                        if (shown != lastShown) { lastShown = shown; report("moq_bg_view", "unix_ms=${System.currentTimeMillis()},leg=$shown") }
                    },
                    stage = { report("moq_bg_stage", it) }, timeline = { report("moq_bg_leg", it) }).also { publisher = it }
            }, changed).also { rig = it }
        }
        val ctx = instrumentation.targetContext
        val intent = LiveIntent("probe", "android-bg", camera = true, mic = true, iso = false, returnOn = false,
            startedAtMs = System.currentTimeMillis())
        // The tap: from a visible activity, as Android 14+ requires for camera and microphone foreground services.
        instrumentation.uiAutomation.executeShellCommand("input keyevent KEYCODE_WAKEUP").close()
        instrumentation.uiAutomation.executeShellCommand("wm dismiss-keyguard").close()
        val shell = instrumentation.startActivitySync(Intent(ctx, studio.conspect.cast.tv.link.ShellActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        instrumentation.waitForIdleSync()
        ctx.startForegroundService(Intent(ctx, LiveService::class.java).setAction(LiveService.ACTION_START)
            .putExtra(LiveService.EXTRA_INTENT, intent.toJson()))
        report("moq_bg", "started")
        Thread.sleep(2_000)
        // The activity goes away (as on Home or its death); the service must not care.
        shell.finish()
        val end = SystemClock.elapsedRealtime() + seconds * 1_000L
        var lastV = 0L; var lastA = 0L; var lastUv = 0L; var lastUa = 0L
        while (SystemClock.elapsedRealtime() < end) {
            Thread.sleep(1_000)
            val p = publisher
            val v = p?.sentVideo ?: 0; val a = p?.sentAudio ?: 0
            // unix_ms: the device wall clock, matched per second against the receiver's RECV-SECOND unix_ms.
            report("moq_bg_tick", "t=${(SystemClock.elapsedRealtime() - end) / 1000 + seconds},unix_ms=${System.currentTimeMillis()},video=${v - lastV}," +
                "audio=${a - lastA},leases=${(leases as? ProbeLeases)?.acquired ?: -1},audio_lag_ms=${rig?.takeAudioLagMs() ?: -1}," +
                "enc_busy=${rig?.videoBusyDrops() ?: -1},unconfirmed_video=${(p?.unconfirmedVideo ?: 0) - lastUv}," +
                "unconfirmed_audio=${(p?.unconfirmedAudio ?: 0) - lastUa},stalls=${p?.stalls ?: 0}," +
                "stalls_recovered=${p?.stallsRecovered ?: 0},switches=${p?.stallSwitches ?: 0},redials=${p?.redials ?: 0}," +
                "unproven=${p?.unprovenSteps ?: 0}")
            lastV = v; lastA = a; lastUv = p?.unconfirmedVideo ?: 0; lastUa = p?.unconfirmedAudio ?: 0
        }
        report("moq_bg_done", "leases=${(leases as? ProbeLeases)?.acquired ?: -1},video=${publisher?.sentVideo},audio=${publisher?.sentAudio}," +
            "unconfirmed_video=${publisher?.unconfirmedVideo},unconfirmed_audio=${publisher?.unconfirmedAudio}")
        if (mode == "start-only") {
            if ((publisher?.sentVideo ?: 0) > 0) report("moq_bg", "start-only-live")
            // Stay live while the script SIGKILLs this process. Ending the instrumentation would let the system
            // tear the process down itself, which is not the kill under test.
            Thread.sleep(120_000)
            return
        }
        // The user's stop, at the end of the scripted run only.
        confirmNotificationStop(ctx)
        Thread.sleep(1_500)
        LiveService.rigFactory = null
    }

    private fun confirmNotificationStop(ctx: android.content.Context) {
        val nm = ctx.getSystemService(android.app.NotificationManager::class.java)!!
        fun press(label: Int) {
            val until = SystemClock.elapsedRealtime() + 3_000
            do {
                val action = nm.activeNotifications.asSequence().flatMap { it.notification.actions.orEmpty().asSequence() }
                    .firstOrNull { it.title.toString() == ctx.getString(label) }
                if (action != null) { action.actionIntent.send(); return }
                Thread.sleep(50)
            } while (SystemClock.elapsedRealtime() < until)
            error("Missing notification action: ${ctx.getString(label)}")
        }
        press(studio.conspect.cast.tv.R.string.live_stop)
        press(studio.conspect.cast.tv.R.string.live_stop_confirm)
    }

    /** Fresh probe tickets the host forwards into the app's files (as MoqProbeInstrumentedTest.RefillLeases). */
    private class RefillPlayLeases(private val file: java.io.File, private val base: String) : LeaseSource {
        private val used = HashSet<String>()
        /** Acquires, and those refused for want of a forwarded ticket (the combined round's return evidence). */
        @Volatile var acquires = 0
        @Volatile var refused = 0
        override fun acquire(): Lease {
            acquires++
            val q = runCatching { file.readLines() }.getOrDefault(emptyList()).map { it.substringAfter(' ') }
                .lastOrNull { it.isNotBlank() && it !in used }
                ?: run { refused++; throw studio.conspect.cast.tv.live.session.LeaseRefused(studio.conspect.cast.tv.live.session.LegFailure.Busy(503)) }
            used += q
            return Lease("refill-${used.size}", 1, "$base?$q", "media", 48_000, SystemClock.elapsedRealtime(), "audio", "video")
        }
        override fun release(lease: Lease) {}
    }

    /**
     * Probe-based combined round (lead, #1070): the real service sends to the receiver, the return plays the probe's
     * output, and the rig records the ISO (its own encoders, the app's ISO store) at the same time; the host cuts the
     * network for 15 s in the middle. Reports per second (sent, return audio, ISO bytes); the host pulls the ISO file
     * and checks it frame-complete across the cut. Probe-based: the return is the probe's stream, not an engine
     * mix-minus.
     */
    @Test fun sendsPlaysAndRecordsThroughACut() {
        assumeTrue(args.getString("moqProbe") == "ci-avd" && args.getString("moqMode") == "combined")
        val seconds = checkNotNull(args.getString("moqSeconds")).toInt()
        val fp = checkNotNull(args.getString("moqFingerprint"))
        val tls = MoqTls(listOf(fp))
        val leases = EnginePublishLeases(HttpsEngineHttp(PinnedTls.factory(fp)), checkNotNull(args.getString("moqReceiver")),
            checkNotNull(args.getString("moqSource")), { checkNotNull(args.getString("moqToken")) }, SystemClock::elapsedRealtime)
        val ctx = instrumentation.targetContext
        val playBase = "https://10.0.2.2:${checkNotNull(args.getString("moqPort")).toInt()}/moq/"
        val playLeases = RefillPlayLeases(java.io.File(ctx.filesDir, "moq-refill.txt"), playBase)
        val clipStore = java.io.File(ctx.noBackupFilesDir, "iso-clips")
        val priorTakes = clipStore.listFiles().orEmpty().map { it.name }.toSet()
        // The return plays the probe, which has its own certificate (run 51862616491: pinned to the receiver's only,
        // the return never connected and played nothing).
        val playTls = MoqTls(listOf(checkNotNull(args.getString("moqPlayFingerprint")) { "moqPlayFingerprint" }))
        var publisher: MoqPublisher? = null
        var rig: LiveRig? = null
        var ret: studio.conspect.cast.tv.live.service.MoqReturnLeg? = null
        LiveService.rigFactory = { c, _, changed ->
            LiveRig(Pattern(), Tone(), LiveVideoConfig(640, 360, 30, 1_000_000), { v, a, asc, key, onView, spec ->
                MoqPublisher(leases, tls, wantVideo = v, wantAudio = a, videoHint = 640 to 360, videoFormat = spec.format, videoConfig = spec.videoConfig, currentSize = spec.currentSize, audioConfig = asc,
                    quality = null, requestKeyframe = key, applyQuality = {}, onView = onView,
                    timeline = { report("moq_combined_leg", it) }).also { publisher = it }
            }, changed, returnFor = { ch -> studio.conspect.cast.tv.live.service.MoqReturnLeg(c, playLeases, playTls, ch).also { ret = it } },
                isoFor = studio.conspect.cast.tv.live.service.RigIso(c, "0")).also { rig = it }
        }
        val intent = LiveIntent("probe", "android-combined", camera = true, mic = true, iso = true, returnOn = true,
            startedAtMs = System.currentTimeMillis())
        instrumentation.uiAutomation.executeShellCommand("input keyevent KEYCODE_WAKEUP").close()
        instrumentation.uiAutomation.executeShellCommand("wm dismiss-keyguard").close()
        val shell = instrumentation.startActivitySync(Intent(ctx, studio.conspect.cast.tv.link.ShellActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        instrumentation.waitForIdleSync()
        ctx.startForegroundService(Intent(ctx, LiveService::class.java).setAction(LiveService.ACTION_START)
            .putExtra(LiveService.EXTRA_INTENT, intent.toJson()))
        report("moq_combined", "started")
        Thread.sleep(2_000)
        shell.finish()
        val end = SystemClock.elapsedRealtime() + seconds * 1_000L
        var lastV = 0L; var lastA = 0L; var lastFrames = 0L
        while (SystemClock.elapsedRealtime() < end) {
            Thread.sleep(1_000)
            val p = publisher; val pl = ret?.player_
            val v = p?.sentVideo ?: 0; val a = p?.sentAudio ?: 0
            val played = pl?.audioPlayedFrames ?: 0
            report("moq_combined_tick", "unix_ms=${System.currentTimeMillis()},video=${v - lastV},audio=${a - lastA}," +
                "sending=${rig?.sending},return_playing=${rig?.returnPlaying},return_frames=${played - lastFrames}," +
                "iso=${rig?.isoRecording},iso_problem=${rig?.isoProblem?.replace(' ', '_')},iso_frames=${rig?.isoStats}")
            lastV = v; lastA = a; lastFrames = played
        }
        report("moq_combined_return", (ret?.player_?.let { "silent_ms=${it.audioSilentMs},${it.renewalReport()}" } ?: "none") +
            ",lease_acquires=${playLeases.acquires},lease_refused=${playLeases.refused},leg_made=${ret != null}")
        // Stop the ISO first (the file is closed and published), then live.
        ctx.startService(Intent(ctx, LiveService::class.java).setAction(LiveService.ACTION_STOP_ISO))
        Thread.sleep(5_000)
        confirmNotificationStop(ctx)
        Thread.sleep(1_500)
        LiveService.rigFactory = null
        // The take, for the host to pull (no_backup/iso-clips/<id>/<status>): the newest complete one.
        // Only a published take counts (mic-complete.mp4); an incomplete one reports its name for the evidence.
        val takes = clipStore.listFiles().orEmpty().filterNot { it.name in priorTakes }
            .flatMap { d -> d.listFiles().orEmpty().toList() }
        val clip = takes.filter { it.name.endsWith("-complete.mp4") }.maxByOrNull { it.lastModified() }
        report("moq_combined_iso", clip?.let { "path=no_backup/iso-clips/${it.parentFile?.name}/${it.name},bytes=${it.length()}" }
            ?: "none:${takes.joinToString("+") { it.name }}")
        // A take that failed the check is kept as recorded: the host pulls it as evidence (lead, run 51873903508).
        takes.filter { it.name == "incomplete.mp4" && it.length() > 0 }.maxByOrNull { it.lastModified() }?.let {
            report("moq_combined_iso_raw", "path=no_backup/iso-clips/${it.parentFile?.name}/${it.name},bytes=${it.length()}")
        }
    }
}
