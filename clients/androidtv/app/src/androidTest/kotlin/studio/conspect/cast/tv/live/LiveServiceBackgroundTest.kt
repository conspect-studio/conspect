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
import studio.conspect.cast.tv.live.service.LiveController
import studio.conspect.cast.tv.live.service.LiveIntentStore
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
        override fun start(encoder: LiveVideoEncoder, cfg: LiveVideoConfig, failed: (Exception) -> Unit) {
            stop.set(false)
            t = Thread {
                var frame = 0
                val period = 1_000_000_000L / cfg.fps
                val start = System.nanoTime()
                while (!stop.get()) {
                    encoder.offerFilled(start + frame * period, { !stop.get() }) { planes ->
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
        assumeTrue(args.getString("moqProbe") == "ci-avd" && mode in setOf("background", "start-only", "resume", "resume-late"))
        // start-only: go live and leave it running, for the script's process-kill check.
        val seconds = if (mode != "background") 10 else checkNotNull(args.getString("moqSeconds")).toInt()
        val tls = MoqTls(listOf(checkNotNull(args.getString("moqFingerprint"))))
        // moqReceiver=<https base>: the real moq-ingest receiver and the app's real lease client for every (re)dial,
        // trusting only the receiver's pinned test certificate. Otherwise the probe with its fixed URL.
        val receiver = args.getString("moqReceiver")
        val leases: LeaseSource = if (receiver != null) {
            EnginePublishLeases(HttpsEngineHttp(PinnedTls.factory(checkNotNull(args.getString("moqFingerprint")))),
                receiver, checkNotNull(args.getString("moqSource")), { checkNotNull(args.getString("moqToken")) },
                System::currentTimeMillis)
        } else ProbeLeases("https://10.0.2.2:${checkNotNull(args.getString("moqPort")).toInt()}/moq/?probe-publish=1")
        var publisher: MoqPublisher? = null
        var rig: LiveRig? = null
        LiveService.rigFactory = { _, _, changed ->
            LiveRig(Pattern(), Tone(), LiveVideoConfig(640, 360, 30, 1_000_000), { v, a, asc, key, onView ->
                MoqPublisher(leases, tls, wantVideo = v, wantAudio = a, videoHint = 640 to 360, audioConfig = asc,
                    quality = null, requestKeyframe = key, applyQuality = {}, onView = onView,
                    stage = { report("moq_bg_stage", it) }, timeline = { report("moq_bg_leg", it) }).also { publisher = it }
            }, changed).also { rig = it }
        }
        val ctx = instrumentation.targetContext
        if (mode == "resume" || mode == "resume-late") {
            // After the script's SIGKILL: this is a new app process. The tap target of "Broadcast interrupted, tap to
            // resume" is ShellActivity with ACTION_RESUME_TAP (LiveNotifications.open); fire exactly that intent.
            // resume-late first ages the persisted intent past the 5-minute window (the clock is simulated, not waited).
            val store = LiveIntentStore(LiveService.intentFile(ctx))
            val kept = store.load()
            report("moq_bg_resume", "intent_kept=${kept != null}")
            if (kept == null) return
            if (mode == "resume-late") store.save(kept.copy(aliveAtMs = System.currentTimeMillis() - LiveController.RESUME_WINDOW_MS - 60_000))
            instrumentation.uiAutomation.executeShellCommand("input keyevent KEYCODE_WAKEUP").close()
            instrumentation.uiAutomation.executeShellCommand("wm dismiss-keyguard").close()
            ctx.startActivity(Intent(ctx, studio.conspect.cast.tv.link.ShellActivity::class.java)
                .setAction(LiveService.ACTION_RESUME_TAP).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP))
            Thread.sleep(10_000)
            val p = publisher
            report("moq_bg_resume", "mode=$mode,video=${p?.sentVideo ?: 0},audio=${p?.sentAudio ?: 0}," +
                "intent_after=${store.load() != null},resumed=${(p?.sentVideo ?: 0) > 0}")
            if (p != null) {
                ctx.startService(Intent(ctx, LiveService::class.java).setAction(LiveService.ACTION_STOP_CONFIRMED))
                Thread.sleep(1_500)
            }
            LiveService.rigFactory = null
            return
        }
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
        var lastV = 0L; var lastA = 0L
        while (SystemClock.elapsedRealtime() < end) {
            Thread.sleep(1_000)
            val p = publisher
            val v = p?.sentVideo ?: 0; val a = p?.sentAudio ?: 0
            report("moq_bg_tick", "t=${(SystemClock.elapsedRealtime() - end) / 1000 + seconds},video=${v - lastV}," +
                "audio=${a - lastA},leases=${(leases as? ProbeLeases)?.acquired ?: -1},audio_lag_ms=${rig?.takeAudioLagMs() ?: -1}," +
                "enc_busy=${rig?.videoBusyDrops() ?: -1}")
            lastV = v; lastA = a
        }
        report("moq_bg_done", "leases=${(leases as? ProbeLeases)?.acquired ?: -1},video=${publisher?.sentVideo},audio=${publisher?.sentAudio}")
        if (mode == "start-only") {
            if ((publisher?.sentVideo ?: 0) > 0) report("moq_bg", "start-only-live")
            // Stay live while the script SIGKILLs this process. Ending the instrumentation would let the system
            // tear the process down itself, which is not the kill under test.
            Thread.sleep(120_000)
            return
        }
        // The user's stop, at the end of the scripted run only.
        ctx.startService(Intent(ctx, LiveService::class.java).setAction(LiveService.ACTION_STOP_CONFIRMED))
        Thread.sleep(1_500)
        LiveService.rigFactory = null
    }
}
