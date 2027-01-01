package studio.conspect.cast.tv.live.lab

import android.app.Activity
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import org.json.JSONObject
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.media.LiveVideoEncoder
import studio.conspect.cast.tv.live.media.PublishClock
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.moq.MoqTls
import studio.conspect.cast.tv.live.service.AudioSource
import studio.conspect.cast.tv.live.service.LiveController
import studio.conspect.cast.tv.live.service.LiveIntent
import studio.conspect.cast.tv.live.service.LiveIntentStore
import studio.conspect.cast.tv.live.service.LiveRig
import studio.conspect.cast.tv.live.service.LiveService
import studio.conspect.cast.tv.live.service.VideoSource
import studio.conspect.cast.tv.live.session.EnginePublishLeases
import studio.conspect.cast.tv.live.session.HttpsEngineHttp
import java.io.File
import java.security.MessageDigest
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import java.util.concurrent.atomic.AtomicBoolean
import javax.net.ssl.SSLContext
import javax.net.ssl.X509TrustManager
import kotlin.math.PI
import kotlin.math.sin

/**
 * DEBUG SOURCE SET ONLY (#1070): the emulator's process-kill check without instrumentation. An instrumented process
 * is treated differently by the system (its death force-stops the package), so the kill, the alert and the tap are
 * exercised on a normal app process:
 *
 *   am start -n <app>/.live.lab.LiveLabActivity --es op start --es receiver <https base> --es source <id>
 *       --es token <ci token> --es pin <sha256>      go live with a pattern and a tone against the CI receiver
 *   am start ... --es op age                         age the persisted intent past the 5-minute resume window
 *   am start ... --es op status                      log whether an intent is persisted
 *   am start ... --es op stop                        the user's stop
 *
 * The config (CI receiver and its per-run test token, never a real credential) is kept in a debug-only file so that
 * [LiveLabInstaller] can install the same rig in a new process after the kill: the resume tap needs it. Never logged.
 * Absent from the release APK: the manifest checker and the release dex check reject any ".live.lab." component.
 */
class LiveLabActivity : Activity() {
    private var done = false

    /**
     * Run 51862616491: every `am start` after the first returned result code=3 (delivered to the task's top, which was
     * the live screen opened from here) and no op ran. The lab now has its own task (manifest: taskAffinity,
     * singleTask, excluded from recents) and takes a new intent here too; every op logs "op=<name> ack=<seq>"
     * so the script waits for its own acknowledgement instead of a fixed sleep.
     */
    override fun onNewIntent(i: Intent) {
        super.onNewIntent(i)
        setIntent(i)
        done = false
    }

    // onResume: the activity is visible, so Android 14+ allows the camera and microphone foreground service types.
    override fun onResume() {
        super.onResume()
        if (done) return
        done = true
        val i = intent
        Log.i(TAG, "op=${i.getStringExtra("op")} ack=${i.getStringExtra("seq") ?: "-"}")
        when (i.getStringExtra("op")) {
            // Design gate 2: the real live screen for the lab broadcast (LiveActivity is not exported).
            "screen" -> {
                // In the app's own task (never the lab's), so the lab's later intents always reach the lab.
                startActivity(Intent(this, studio.conspect.cast.tv.live.ui.LiveActivity::class.java)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_ENGINE, "lab")
                    .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_OBJECT, "android-lab")
                    .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_DESTINATION, "Lab studio"))
                Log.i(TAG, "op=screen")
            }
            // The activity-open check (lead, after run 51856589238): each screen opened once from a debug entry, so a
            // crash on open fails the run in under a minute. Only the app's own screens, by fixed name.
            "open" -> {
                val target = when (i.getStringExtra("screen")) {
                    "iso" -> ".iso.ui.IsoActivity"
                    "library" -> ".iso.library.IsoLibraryActivity"
                    "account" -> ".live.ui.AccountActivity"
                    "shell" -> ".link.ShellActivity"
                    else -> null
                }
                target?.let { startActivity(Intent().setClassName(this, "studio.conspect.cast.tv$it").addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) }
                Log.i(TAG, "op=open screen=${i.getStringExtra("screen")} started=${target != null}")
            }
            // Lead (run 51890651300): one source's unexpected throw must fail that source only. The next pass through
            // the named fault point throws once; the harness checks the process, the other medium and the restart.
            "fault" -> {
                val point = i.getStringExtra("point")?.takeIf { it in FAULT_POINTS }
                studio.conspect.cast.tv.live.media.Faults.inject = point
                Log.i(TAG, "op=fault point=${point ?: "-"}")
            }
            // Lead (run 51959080246, a native crash at an encoder restart): N rebuilds of the live encoder while the
            // camera runs, with a camera and an ISO rebuild every 10th. Paced by the rig's own thread (each restart is
            // posted after the last), so the race window is hit at every frame phase.
            "stress" -> {
                val n = i.getStringExtra("n")?.toIntOrNull()?.coerceIn(1, 200) ?: 50
                val rig = LiveLabInstaller.rig ?: run { Log.i(TAG, "op=stress no-rig"); return }
                val h = Handler(Looper.getMainLooper())
                Log.i(TAG, "op=stress n=$n")
                var k = 0
                h.post(object : Runnable {
                    override fun run() {
                        k++
                        rig.labRestart(when { k % 10 == 5 -> "camera"; k % 10 == 0 -> "iso"; k % 10 == 3 || k % 10 == 7 -> "switch"; else -> "encoder" })
                        if (k < n) h.postDelayed(this, 150L + (k * 37L) % 120) else Log.i(TAG, "stress done n=$n")
                    }
                })
            }
            "mute" -> { startService(Intent(this, LiveService::class.java).setAction(LiveService.ACTION_TOGGLE_MUTE)); Log.i(TAG, "op=mute") }
            "start" -> {
                val cfg = JSONObject().put("receiver", i.getStringExtra("receiver")).put("source", i.getStringExtra("source"))
                    .put("token", i.getStringExtra("token")).put("pin", i.getStringExtra("pin"))
                    .put("real", i.getStringExtra("real") == "1").put("iso", i.getStringExtra("iso") == "1")
                    .put("iso_size", i.getStringExtra("iso_size") ?: "")
                labFile(this).writeText(cfg.toString())
                LiveLabInstaller.install(this)
                val live = LiveIntent("lab", "android-lab", camera = true, mic = true, iso = i.getStringExtra("iso") == "1", returnOn = false,
                    startedAtMs = System.currentTimeMillis())
                val svc = Intent(this, LiveService::class.java).setAction(LiveService.ACTION_START)
                    .putExtra(LiveService.EXTRA_INTENT, live.toJson())
                if (android.os.Build.VERSION.SDK_INT >= 26) startForegroundService(svc) else startService(svc)
                Log.i(TAG, "op=start")
            }
            "age" -> {
                val store = LiveIntentStore(LiveService.intentFile(this))
                val kept = store.load()
                kept?.let { store.save(it.copy(aliveAtMs = System.currentTimeMillis() - LiveController.RESUME_WINDOW_MS - 60_000)) }
                Log.i(TAG, "op=age intent=${if (kept != null) "present" else "absent"}")
            }
            // The ISO kill round (#1070, lead: an abrupt end loses seconds, not the take): after a SIGKILL mid-take, the
            // library's first use runs recovery; report each take by status name and size (no ids beyond the path).
            "recover" -> studio.conspect.cast.tv.iso.IsoController.get(this).library({ st ->
                st.list().map { c -> c to runCatching { st.playbackFile(c.id) }.getOrNull() } to
                    st.incompleteIds().map { id -> id to st.needsRepairBytes(id) }
            }) { r ->
                val clips = r.getOrNull()?.first.orEmpty()
                val root = noBackupFilesDir.canonicalPath
                // Takes that failed the check: kept, and the harness pulls them as evidence (lead).
                for ((id, bytes) in r.getOrNull()?.second.orEmpty())
                    Log.i(TAG, "op=recover needs_repair bytes=$bytes path=no_backup/iso-clips/$id/incomplete.mp4")
                for ((c, f) in clips) {
                    val rel = f?.canonicalPath?.takeIf { it.startsWith("$root/") }?.removePrefix("$root/")
                    Log.i(TAG, "op=recover clip status=${c.status} bytes=${c.bytes} path=no_backup/$rel")
                }
                Log.i(TAG, "op=recover clips=${clips.size} ok=${r.isSuccess}")
            }
            // Lead (foreground promise): starts the service can no longer keep with capture types. Each must keep the
            // promise and stop: no crash, nothing captured, no live notification.
            "bad-start" -> {
                val svc = Intent(this, LiveService::class.java).setAction(LiveService.ACTION_START).putExtra(LiveService.EXTRA_INTENT, "{bad")
                if (android.os.Build.VERSION.SDK_INT >= 26) startForegroundService(svc) else startService(svc)
                Log.i(TAG, "op=bad-start")
            }
            "resume-empty" -> {
                LiveIntentStore(LiveService.intentFile(this)).clear()
                val svc = Intent(this, LiveService::class.java).setAction(LiveService.ACTION_RESUME_TAP)
                if (android.os.Build.VERSION.SDK_INT >= 26) startForegroundService(svc) else startService(svc)
                Log.i(TAG, "op=resume-empty")
            }
            "status" -> Log.i(TAG, "op=status intent=${if (LiveIntentStore(LiveService.intentFile(this)).load() != null) "present" else "absent"}")
            "stop" -> {
                // Explicit lab teardown uses the same direct stop as the in-app hold, not a bare notification tap.
                val connection = object : android.content.ServiceConnection {
                    override fun onServiceConnected(name: android.content.ComponentName, binder: android.os.IBinder) {
                        try { (binder as LiveService.Local).service.stopLive() } finally { unbindService(this) }
                    }
                    override fun onServiceDisconnected(name: android.content.ComponentName) = Unit
                }
                bindService(Intent(this, LiveService::class.java), connection, BIND_AUTO_CREATE)
                Log.i(TAG, "op=stop")
            }
        }
        // Leave for the next op: the lab's task goes to the back so the screen it opened is the one shown.
        Handler(Looper.getMainLooper()).postDelayed({ moveTaskToBack(true) }, 1_500)
    }

    companion object {
        const val TAG = "LiveLab"
        /** The fault points a lab op may arm (the media callbacks behind the fault boundary). */
        val FAULT_POINTS = setOf("camera", "mic", "video-encoder", "audio-encoder", "iso")
        fun labFile(c: Context) = File(c.noBackupFilesDir, "live-lab.json")
    }
}

/** Installs the lab rig at every start of the main process while a lab config exists (after a kill, too). */
class LiveLabInstaller : ContentProvider() {
    override fun onCreate(): Boolean { context?.let { if (LiveLabActivity.labFile(it).exists()) install(it) }; return true }
    override fun query(u: Uri, p: Array<out String>?, s: String?, a: Array<out String>?, o: String?): Cursor? = null
    override fun getType(u: Uri): String? = null
    override fun insert(u: Uri, v: ContentValues?): Uri? = null
    override fun delete(u: Uri, s: String?, a: Array<out String>?) = 0
    override fun update(u: Uri, v: ContentValues?, s: String?, a: Array<out String>?) = 0

    companion object {
        /** The installed rig, for the stress op only. */
        @Volatile internal var rig: studio.conspect.cast.tv.live.service.LiveRig? = null

        fun install(context: Context) {
            val cfg = runCatching { JSONObject(LiveLabActivity.labFile(context).readText()) }.getOrNull() ?: return
            val pin = cfg.getString("pin")
            LiveService.rigFactory = { _, _, changed ->
                val leases = EnginePublishLeases(HttpsEngineHttp(pinned(pin)), cfg.getString("receiver"), cfg.getString("source"),
                     { cfg.getString("token") }, SystemClock::elapsedRealtime)
                var publisher: MoqPublisher? = null
                // real=1 (screenshots): the emulator's camera and mic, so the live screen shows what a phone shows.
                val real = cfg.optBoolean("real")
                val camId = if (real) studio.conspect.cast.tv.live.service.CameraChoice.initial(studio.conspect.cast.tv.live.service.cameraList(
                    context.getSystemService(android.hardware.camera2.CameraManager::class.java))) else null
                val video: VideoSource = camId?.let { studio.conspect.cast.tv.live.service.CameraVideoSource(context, it) } ?: Pattern()
                val audio: AudioSource = if (real) studio.conspect.cast.tv.live.service.MicAudioSource(context) else Tone()
                // Which source this round really uses (lead: always say it). real=1 without a camera falls to the pattern.
                Log.i(LiveLabActivity.TAG, "rig source video=${if (camId != null) "camera" else "pattern"} audio=${if (real) "mic" else "tone"} iso=${cfg.optBoolean("iso")}")
                val rig = LiveRig(video, audio, LiveVideoConfig(640, 360, 30, 1_000_000), { v, a, asc, key, onView, spec ->
                    MoqPublisher(leases, MoqTls(listOf(pin)), wantVideo = v, wantAudio = a, videoHint = 640 to 360, videoFormat = spec.format, videoConfig = spec.videoConfig, currentSize = spec.currentSize,
                        audioConfig = asc, quality = null, requestKeyframe = key, applyQuality = {}, onView = onView)
                        .also { publisher = it }
                }, changed, isoFor = if (cfg.optBoolean("iso")) studio.conspect.cast.tv.live.service.RigIso(context) { video.cameraId ?: camId ?: "0" } else null,
                    // Lead item 3: a small ISO ("WxH") proves or refutes CPU starvation of the software encoder.
                    isoConfig = Regex("""(\d{3,4})x(\d{3,4})""").matchEntire(cfg.optString("iso_size"))?.let {
                        LiveVideoConfig(it.groupValues[1].toInt(), it.groupValues[2].toInt(), 30, 1_000_000)
                    })
                // One line every 2 s while sending: the emulator check's app-side evidence (no ids, no URLs).
                val h = Handler(Looper.getMainLooper())
                val started = SystemClock.elapsedRealtime()
                h.post(object : Runnable {
                    override fun run() {
                        publisher?.let { Log.i(LiveLabActivity.TAG, "sent video=${it.sentVideo} audio=${it.sentAudio} t=${(SystemClock.elapsedRealtime() - started) / 1000}") }
                        if (SystemClock.elapsedRealtime() - started < 600_000) h.postDelayed(this, 2_000)
                    }
                })
                rig.also { LiveLabInstaller.rig = it }
            }
            Log.i(LiveLabActivity.TAG, "rig installed")
        }

        private fun pinned(sha256Hex: String) = SSLContext.getInstance("TLS").apply {
            init(null, arrayOf(object : X509TrustManager {
                override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?) = throw CertificateException("no client certs")
                override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?) {
                    val leaf = chain?.firstOrNull() ?: throw CertificateException("empty chain")
                    val got = MessageDigest.getInstance("SHA-256").digest(leaf.encoded).joinToString("") { "%02x".format(it) }
                    if (got != sha256Hex.lowercase()) throw CertificateException("not the lab pin")
                }
                override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
            }), null)
        }.socketFactory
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
        @Volatile override var level = 0
        private val stop = AtomicBoolean()
        private var t: Thread? = null
        override fun start(sink: (ShortArray, Long) -> Unit, failed: (Exception) -> Unit) {
            stop.set(false)
            t = Thread {
                android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_AUDIO)
                var sample = 0L
                val start = System.nanoTime()
                while (!stop.get()) {
                    val block = ShortArray(1024) { i -> (8000 * sin(2 * PI * 440 * (sample + i) / 48_000)).toInt().toShort() }
                    level = studio.conspect.cast.tv.live.service.MicLevel.of(block)
                    sink(block, start + sample * 1_000_000_000L / 48_000)
                    sample += 1024
                    val wait = (start + sample * 1_000_000_000L / 48_000 - System.nanoTime()) / 1_000_000
                    if (wait > 0) Thread.sleep(wait)
                }
            }.apply { isDaemon = true; start() }
        }
        override fun stop() { stop.set(true); t?.join(1_000) }
    }
}
