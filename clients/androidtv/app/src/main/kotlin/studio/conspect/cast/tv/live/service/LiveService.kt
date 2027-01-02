package studio.conspect.cast.tv.live.service

import android.app.ActivityManager
import android.app.ApplicationExitInfo
import android.app.NotificationManager
import android.app.Service
import android.content.ComponentName
import android.content.Context
import android.content.ServiceConnection
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.wifi.WifiManager
import android.os.Binder
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import java.io.File
import studio.conspect.cast.tv.R

/**
 * The broadcast's owner (owner decision, #1070). Camera, mic, encoders, publisher, return and ISO live here, not in an
 * activity: activities only attach, and a disappearing preview surface touches nothing live.
 *
 * - Started (startForegroundService + startForeground) only from a visible activity after the user's tap, as Android
 *   14+ requires for camera/microphone types. Types: camera when camera is wanted, microphone when mic is wanted,
 *   mediaPlayback when the return plays.
 * - Keeps going on lock, Home, app switch, recents swipe ([onTaskRemoved] does nothing; stopWithTask=false), rotation,
 *   activity death and low memory. Partial wake lock and a Wi-Fi low-latency lock while live.
 * - Follows the default network: a change redials at once.
 * - Only the user's stop ends it ([LiveController]); dismissing the notification counts.
 */
class LiveService : Service() {
    companion object {
        const val ACTION_START = "studio.conspect.cast.tv.live.START"
        const val ACTION_TOGGLE_MUTE = "studio.conspect.cast.tv.live.MUTE"
        const val ACTION_STOP_ASK = "studio.conspect.cast.tv.live.STOP_ASK"
        const val ACTION_STOP_CANCEL = "studio.conspect.cast.tv.live.STOP_CANCEL"
        const val ACTION_STOP_CONFIRMED = "studio.conspect.cast.tv.live.STOP"
        const val ACTION_STOP_ISO = "studio.conspect.cast.tv.live.STOP_ISO"
        const val ACTION_DISMISSED = "studio.conspect.cast.tv.live.DISMISSED"
        const val ACTION_RESUME_TAP = "studio.conspect.cast.tv.live.RESUME"
        /** A tap past the resume window, from the visible activity by plain startService: no foreground promise. */
        const val ACTION_LATE_TAP = "studio.conspect.cast.tv.live.LATE_TAP"
        /** Sign in (session lost, refresh refused), then straight back to live with the same destination. */
        const val ACTION_SIGN_IN_RESUME = "studio.conspect.cast.tv.live.SIGN_IN_RESUME"
        const val EXTRA_INTENT = "live_intent"

        internal fun intentFile(context: Context) = File(context.noBackupFilesDir, "live-intent.json")
        internal fun stopPromptFile(context: Context) = File(context.noBackupFilesDir, "live-stop-prompt")
        internal fun outcomeFile(context: Context) = File(context.noBackupFilesDir, "live-outcome.txt")
        private const val HEARTBEAT_MS = 60_000L
        private const val MONITOR_MS = 1_000L

        /** Persistence is best-effort while media is live; disk exhaustion must not kill the service. */
        internal fun persistLive(label: String, write: () -> Unit): Boolean = try {
            write(); true
        } catch (e: Exception) {
            android.util.Log.w("LiveStorage", "$label persistence failed: ${e.javaClass.simpleName}")
            false
        }

        internal fun heartbeatWrite(write: () -> Unit, reschedule: () -> Unit): Boolean {
            persistLive("intent heartbeat", write)
            reschedule()
            return true
        }

        /** Builds the media side for an intent. Set by the connected flow (and by the emulator background test). */
        /** "You left the app" waits this long, so a rotation or a lab move never raises it. */
        const val LEFT_ALERT_DELAY_MS = 2_000L
        @Volatile internal var rigFactory: ((Context, LiveIntent, onChanged: () -> Unit) -> MediaRig)? = null
        @Volatile internal var activeRig: MediaRig? = null
        // The running destination remains authoritative even when persistence failed or is stale.
        @Volatile internal var activeIntent: LiveIntent? = null
        @Volatile internal var activeBroadcast = false
            set(value) {
                field = value
                if (!value) activeIntent = null
            }

        /** Called from the app's start: a persisted intent means the last process died while live. */
        internal fun checkInterrupted(context: Context, by: String = "app-start") {
            val store = LiveIntentStore(intentFile(context))
            val intent = try { store.load() } catch (e: Exception) {
                android.util.Log.w("LiveStorage", "interrupted intent read failed: ${e.javaClass.simpleName}")
                return
            } ?: return
            val exit = lastExit(context, intent.startedAtMs)
            restoreInterrupted(context, store, { it == intent }, exit, by)
        }

        internal fun restoreWatchdog(context: Context, binding: WatchdogBinding, exit: ExitKind): Boolean =
            restoreInterrupted(context, LiveIntentStore(intentFile(context)), binding::matches, exit, "watchdog")

        private fun restoreInterrupted(context: Context, store: LiveIntentStore, matches: (LiveIntent) -> Boolean,
            exit: ExitKind, by: String): Boolean {
            // The phone booted after the broadcast was last alive: with a nearly empty battery stored, it died of it.
            val bootedAtMs = System.currentTimeMillis() - SystemClock.elapsedRealtime()
            var matched = false
            persistLive("interruption recovery") {
                matched = InterruptionRecovery.restore(store, matches, exit, bootedAtMs) { fx ->
                    applyRecovery(context, by, fx)
                }
            }
            return matched
        }

        private fun applyRecovery(context: Context, by: String, fx: RecoveryEffect, correcting: Boolean = false) {
            when (fx) {
                is RecoveryEffect.Record -> {
                    persistLive("interrupted outcome") { OutcomeStore(outcomeFile(context)).record(fx.record) }
                    if (correcting) android.util.Log.i(ALERT_TAG, "corrected to=${fx.record.outcome} sent=${fx.record.everSent}")
                    else android.util.Log.i(ALERT_TAG, "outcome=${fx.record.outcome} sent=${fx.record.everSent} by=$by")
                }
                is RecoveryEffect.Post -> {
                    LiveNotifications.channels(context)
                    context.getSystemService(NotificationManager::class.java)
                        ?.notify(LiveNotifications.ID_ALERT, LiveNotifications.interrupted(context, by, fx.isoOnly))
                    // One line per poster (no ids, no URLs): lets the emulator check tell the watchdog, the sticky
                    // restart and the app start apart.
                    android.util.Log.i(ALERT_TAG, "posted by=$by")
                }
                RecoveryEffect.Cancel -> context.getSystemService(NotificationManager::class.java)?.cancel(LiveNotifications.ID_ALERT)
            }
        }

        /** Log tag of the interrupted-alert posters. */
        internal const val ALERT_TAG = "LiveAlert"

        /**
         * The recorded exit of the main (live) process since [sinceMs], or null while the system has not recorded it
         * yet (the watchdog can learn of the death first).
         */
        internal fun recordedExit(context: Context, sinceMs: Long): ExitKind? {
            if (Build.VERSION.SDK_INT < 30) return ExitKind.OTHER
            val am = context.getSystemService(ActivityManager::class.java) ?: return ExitKind.OTHER
            val last = runCatching {
                am.getHistoricalProcessExitReasons(context.packageName, 0, 16)
                    .firstOrNull { it.processName == context.packageName && it.timestamp >= sinceMs }
            }.getOrNull() ?: return null
            return if (last.reason == ApplicationExitInfo.REASON_USER_REQUESTED) ExitKind.USER_REQUESTED else ExitKind.OTHER
        }

        /**
         * The user's stop arrived after the watchdog had already announced "interrupted": withdraw the alert, end the
         * broadcast as "Stopped by you", clear the intent. Only while the intent is still there (no tap yet).
         */
        internal fun correctToStoppedByYou(context: Context, binding: WatchdogBinding) {
            persistLive("late-stop recovery") {
                InterruptionRecovery.correct(LiveIntentStore(intentFile(context)), binding) { fx ->
                    applyRecovery(context, "watchdog", fx, correcting = true)
                }
            }
        }

        /**
         * Android 11+: a stop from the task manager / settings is REASON_USER_REQUESTED, the user's stop. Only the main
         * (live) process counts, and only an exit after this broadcast started: the watchdog process's own exit, or an
         * exit from an earlier session, never decides (either could wrongly read as "Stopped by you"). No such exit
         * recorded yet (the watchdog can be told before the system records it): OTHER, so the user is told.
         */
        private fun lastExit(context: Context, sinceMs: Long): ExitKind = recordedExit(context, sinceMs) ?: ExitKind.OTHER
    }

    /** Activities bind to attach a preview and read state; binding never starts or stops anything. */
    inner class Local : Binder() { val service: LiveService get() = this@LiveService }

    private val main = Handler(Looper.getMainLooper())
    private var stopPrompt: StopPrompt? = null
    private lateinit var stopPromptStore: StopPromptStore
    private val expireStopPrompt = Runnable {
        clearStopPrompt()
        apply(controller.on(LiveEvent.StopCancel))
    }
    private val controller = LiveController()
    private var latestStartId: Int? = null
    private val pendingSaves = IsoSaveLeases({ main.removeCallbacks(it) }, { controller.mode is LiveMode.Running }) {
        releaseLocks()
        stopSelfIfIdle()
    }

    private fun stopTake(active: LiveRig) {
        val done = pendingSaves.begin()
        // Bound the foreground lease if the disk hangs. Timeout never authorizes publication.
        main.postDelayed(done, 30_000L)
        active.stopIso { main.post(done) }
    }
    private lateinit var store: LiveIntentStore
    private var terminalIsoFailure: LiveEffect.IsoFailure? = null
    private var wake: PowerManager.WakeLock? = null
    private var wifi: WifiManager.WifiLock? = null
    private var netCallback: ConnectivityManager.NetworkCallback? = null
    private var lastNetwork: Network? = null
    private val listeners = ArrayList<(LiveController) -> Unit>()

    /** The media side (camera/mic/encoders/publisher/return/ISO), built by [rigFactory] at start. */
    internal var rig: MediaRig? = null
    private var governor = DeviceGovernor()
    private var encoderLoad = EncoderLoad()
    private var lastStep = DeviceStep.FULL
    private var offScreen = OffScreenTracker()
    private var battery = BatteryWarning()
    /** The level last stored with the intent; it is saved again on a change at or under 15 % (inferred deaths). */
    private var storedBattery = -1 to false
    @Volatile private var lastFacts: DeviceFacts? = null

    /** The battery line the live screen shows (15, 10, 5 % unplugged), or null. */
    internal val batteryWarning: String? get() = battery.showing?.let { percent ->
        val running = controller.mode as? LiveMode.Running ?: return@let null
        if (running.live) BatteryWarning.screenText(percent) else "Battery $percent % · plug in to keep recording"
    }

    /**
     * Android is switching the phone off (lead, #1070): the only end besides the user's stop. Live and the ISO stop
     * (the ISO's fragments are fsynced every ~1 s as they are written, so at most the open second is lost if Android
     * does not wait for the clean close); the publisher's stop releases its lease. The outcome says battery only when
     * it really was nearly empty and unplugged, else "phone switched off".
     */
    private val shutdown = object : android.content.BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action != Intent.ACTION_SHUTDOWN) return
            val f = runCatching { deviceFacts() }.getOrNull() ?: lastFacts
            val low = f != null && !f.charging && f.batteryPercent in 0..LiveIntent.FLAT_PERCENT
            android.util.Log.i(ALERT_TAG, "shutdown battery_low=$low")
            apply(controller.on(LiveEvent.PhoneShutdown(low)))
        }
    }
    private var shutdownRegistered = false
    /** The alert last posted under [LiveNotifications.ID_EVENT]: battery is withdrawn on charge, live ones on Stop live. */
    private var lastEvent: OffScreenEvent? = null
    private var lastRefused: studio.conspect.cast.tv.live.session.RefusedPart? = null
    private var lastPerson: studio.conspect.cast.tv.live.session.PersonReason? = null
    private var lastOtherDevice = false

    private fun watchShutdown(on: Boolean) {
        if (on == shutdownRegistered) return
        shutdownRegistered = on
        // A protected system broadcast: only the system sends it, so exported is safe and required to receive it.
        if (on) {
            val f = android.content.IntentFilter(Intent.ACTION_SHUTDOWN)
            if (Build.VERSION.SDK_INT >= 33) registerReceiver(shutdown, f, RECEIVER_EXPORTED) else registerReceiver(shutdown, f)
        } else runCatching { unregisterReceiver(shutdown) }
    }
    /** Activities showing the broadcast (bound and resumed); zero means the user is away from the app. */
    private var visibleScreens = 0
    private var lastOngoing: Pair<String, String>? = null
    /** The engine confirmed media at least once since this broadcast started: later silence is "not sending". */
    @Volatile internal var everSent = false
    /** The running broadcast's start (wall clock), for its outcome record. */
    private var startedWallMs = 0L
        private set

    /** The phone's hold, for the catalog's rotation (the receiver turns the picture upright; moq-ingest). */
    private val displays = object : android.hardware.display.DisplayManager.DisplayListener {
        override fun onDisplayAdded(id: Int) {}
        override fun onDisplayRemoved(id: Int) {}
        override fun onDisplayChanged(id: Int) { if (id == android.view.Display.DEFAULT_DISPLAY) displayRotated() }
    }

    private fun displayRotated() {
        val d = getSystemService(android.hardware.display.DisplayManager::class.java)?.getDisplay(android.view.Display.DEFAULT_DISPLAY) ?: return
        val r = rig as? LiveRig ?: return
        r.displayRotated(d.rotation)
        main.post { android.util.Log.i("LiveService", "rotation display=${d.rotation * 90} sent=${r.sentRotation}") }
    }

    override fun onCreate() {
        super.onCreate()
        getSystemService(android.hardware.display.DisplayManager::class.java)?.registerDisplayListener(displays, main)
        store = LiveIntentStore(intentFile(this))
        stopPromptStore = StopPromptStore(stopPromptFile(this))
        LiveNotifications.channels(this)
    }

    override fun onBind(intent: Intent?): IBinder = Local()

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        latestStartId = startId
        if (intent == null) {
            // A sticky restart after the system killed us while live. Android 14+ does not allow camera or mic to be
            // reopened from here, so the persisted intent becomes "Broadcast interrupted, tap to resume".
            if (controller.mode == LiveMode.Idle) checkInterrupted(this, by = "sticky-restart")
            stopSelfIfIdle()
            return START_NOT_STICKY
        }
        when (intent.action) {
            // Both come from startForegroundService: startForeground is called on EVERY path, first (lead: a stop before
            // it is ForegroundServiceDidNotStartInTime, a process kill), and before camera/mic open.
            ACTION_START -> {
                val running = controller.mode as? LiveMode.Running
                if (running != null) {
                    // A duplicate still owes Android a foreground notification, bound to the running broadcast.
                    promise(running.intent)
                    return START_STICKY
                }
                val parsed = intent.getStringExtra(EXTRA_INTENT)?.let(LiveIntent::parse)
                // The selected session can be discarded after the activity queues this start.
                if (parsed != null && !LiveConnection.installForStart(parsed.engineId, parsed.objectId)) {
                    keepPromiseAndStop(if (LiveConnection.isConnecting(parsed.engineId, parsed.objectId))
                        "Wait for the connection to finish, then try Go live again."
                    else "Connect to the studio again to go live.")
                    // The screen released its preview before queuing this start. No rig owns it now.
                    publish()
                } else if (promise(parsed)) {
                    val fresh = checkNotNull(parsed).copy(watchId = java.util.UUID.randomUUID().toString())
                    apply(controller.on(LiveEvent.UserStart(fresh, SystemClock.elapsedRealtime())))
                }
            }
            ACTION_RESUME_TAP -> {
                // The notification routes through ShellActivity. A direct service start grants no capture consent.
                // The debug promise probe still starts this action as a foreground service.
                keepPromiseAndStop(null)
            }
            // The activity already opened preview. Never turn an interruption alert into capture consent.
            ACTION_LATE_TAP -> readLiveIntent("late tap")?.let { kept ->
                if (controller.mode is LiveMode.Running || kept.startedAtMs != intent.getLongExtra("interruptedStart", -1L)) return@let
                if (controller.mode == LiveMode.Idle) controller.on(LiveEvent.Restored(kept, ExitKind.OTHER))
                apply(controller.on(LiveEvent.OpenInterruptedPreview))
            }
            ACTION_TOGGLE_MUTE -> apply(controller.on(LiveEvent.ToggleMute))
            ACTION_STOP_ASK -> askStop(intent)
            ACTION_STOP_CANCEL, ACTION_STOP_CONFIRMED -> receiveStopAnswer(intent)
            ACTION_STOP_ISO -> stopIso()
            ACTION_DISMISSED -> apply(controller.on(LiveEvent.NotificationDismissed))
        }
        if (controller.mode !is LiveMode.Running) stopSelfIfIdle()
        // Sticky while live: after a kill the system restarts us with a null intent (handled above).
        return if (controller.mode is LiveMode.Running) START_STICKY else START_NOT_STICKY
    }

    private fun askStop(delivery: Intent) {
        val running = controller.mode as? LiveMode.Running ?: return
        if (!running.live || delivery.data != LiveNotifications.stopAskIntent(this, running.intent.startedAtMs).data) return
        clearStopPrompt()
        val prompt = StopPrompt.create(running.intent.startedAtMs, SystemClock.elapsedRealtime())
        stopPrompt = prompt
        // A failed disk write still allows an in-process confirmation, never a fresh-process one.
        persistLive("stop prompt") { stopPromptStore.save(prompt) }
        apply(controller.on(LiveEvent.StopAsk))
        main.postDelayed(expireStopPrompt, StopPrompt.WINDOW_MS)
    }

    private fun clearStopPrompt() {
        main.removeCallbacks(expireStopPrompt)
        stopPrompt = null
        persistLive("stop prompt clear") { stopPromptStore.clear() }
    }

    private fun receiveStopAnswer(delivery: Intent) {
        val confirm = delivery.action == ACTION_STOP_CONFIRMED
        val token = delivery.data?.takeIf { it.scheme == "conspect-live-stop" }?.schemeSpecificPart ?: return
        when (val mode = controller.mode) {
            is LiveMode.Running -> {
                val prompt = stopPrompt ?: return
                if (!mode.live || !controller.confirmingStop || prompt.token != token ||
                    prompt.startedAtMs != mode.intent.startedAtMs) return
                val allowed = prompt.accepts(mode.intent.startedAtMs, token, SystemClock.elapsedRealtime())
                clearStopPrompt()
                apply(controller.on(if (confirm && allowed) LiveEvent.StopLiveConfirmed else LiveEvent.StopCancel))
            }
            LiveMode.Idle -> {
                val prompt = runCatching { stopPromptStore.load() }.getOrNull() ?: return
                if (!prompt.accepts(prompt.startedAtMs, token, SystemClock.elapsedRealtime())) return
                if (!confirm) { clearStopPrompt(); return }
                // A just-confirmed tap may reach a fresh process after the watchdog announced interruption.
                // Never restore or stop whatever other broadcast happens to be persisted by delivery time.
                val kept = readLiveIntent("stop tap") ?: return
                if (!kept.sending || !prompt.accepts(kept.startedAtMs, token, SystemClock.elapsedRealtime())) return
                clearStopPrompt()
                controller.on(LiveEvent.Restored(kept, ExitKind.OTHER))
                startedWallMs = kept.startedAtMs; everSent = kept.sent
                apply(controller.on(LiveEvent.StopLiveConfirmed))
            }
            else -> Unit
        }
    }

    /** Recents swipe: nothing stops (stopWithTask=false in the manifest). */
    override fun onTaskRemoved(rootIntent: Intent?) {}

    override fun onTrimMemory(level: Int) { super.onTrimMemory(level); rig?.trimMemory() }

    /** Bound to [LiveWatchdog] while live: if this process dies, the watchdog alerts at once. */
    private val watchdogConn = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {}
        // The binding remains active; Android reconnects it if the watchdog process dies.
        override fun onServiceDisconnected(name: ComponentName?) {}
    }
    private var watching = false

    private fun watch(binding: WatchdogBinding?) {
        if (binding != null && !watching) watching = runCatching {
            bindService(LiveWatchdog.bindIntent(this, binding), watchdogConn, Context.BIND_AUTO_CREATE or Context.BIND_IMPORTANT)
        }.getOrDefault(false)
        else if (binding == null && watching) { watching = false; runCatching { unbindService(watchdogConn) } }
    }

    override fun onDestroy() {
        main.removeCallbacks(expireStopPrompt)
        pendingSaves.destroy()
        if (activeRig === rig) { activeRig = null; activeBroadcast = false }
        else if (rig == null && activeRig == null) activeBroadcast = false
        runCatching { getSystemService(android.hardware.display.DisplayManager::class.java)?.unregisterDisplayListener(displays) }
        // Destroyed while live only when the system kills us; the persisted intent stays for "tap to resume".
        watch(null)
        watchShutdown(false)
        val destroyedRig = rig
        rig = null
        if (activeRig === destroyedRig) activeRig = null
        destroyedRig?.release()
        releaseLocks()
        unwatchNetwork()
        super.onDestroy()
    }

    /** In-app hold-to-stop (live only) and Stop all. */
    internal fun stopLive() {
        apply(controller.on(LiveEvent.StopLiveConfirmed))
    }
    internal fun stopIso() = apply(controller.on(LiveEvent.StopIso))
    internal fun stopAll() = apply(controller.on(LiveEvent.StopAll))
    internal fun toggleMute() = apply(controller.on(LiveEvent.ToggleMute))
    internal fun setReturn(on: Boolean) = apply(controller.on(LiveEvent.SetReturn(on)))
    internal fun state(): LiveController = controller
    internal fun observe(l: (LiveController) -> Unit) { listeners += l; l(controller) }
    internal fun unobserve(l: (LiveController) -> Unit) { listeners -= l }
    internal fun callStarted() = apply(controller.on(LiveEvent.CallStarted))
    internal fun callEnded() = apply(controller.on(LiveEvent.CallEnded))

    /**
     * False when Android refuses the foreground start (a permission revoked since the readiness check, or a start
     * that was not from a visible app). Nothing is captured then; the activity shows the readiness check again.
     */
    /**
     * Keeps the startForegroundService promise for [i] (null: nothing stored, or a bad start). True: in the
     * foreground with the broadcast's types, go on. False: the promise was kept without capture types and the service
     * is stopping, with the reason shown to the person (ForegroundPlan). Never leaves the promise unkept.
     */
    private fun promise(i: LiveIntent?): Boolean {
        val plan = ForegroundPlan.of(i, granted(android.Manifest.permission.CAMERA), granted(android.Manifest.permission.RECORD_AUDIO))
        if (plan is ForegroundPlan.PromiseOnly) { keepPromiseAndStop(plan.why); return false }
        return try { foregroundOrThrow(checkNotNull(i)); true } catch (e: RuntimeException) {
            // Still refused (a type the system will not grant now): keep the promise untyped, then stop and say why.
            android.util.Log.w("LiveService", "foreground start refused: ${e.javaClass.simpleName}")
            keepPromiseAndStop("Android refused to start the broadcast · open Conspect and try again")
            false
        }
    }

    private fun granted(p: String) = checkSelfPermission(p) == android.content.pm.PackageManager.PERMISSION_GRANTED

    /**
     * startForeground with no capture type (mediaPlayback: declared, no runtime prerequisite on Android 14+), then
     * straight out of the foreground, the notification removed. [why] non-null: a quiet note for the person.
     * Nothing is captured and the live notification never stays.
     */
    private fun keepPromiseAndStop(why: String?) {
        // Already live (a stray start into a running broadcast): the promise is kept by renewing the live
        // foreground as it is; the broadcast is never taken out of the foreground by a bad start.
        (controller.mode as? LiveMode.Running)?.let { r ->
            runCatching { foregroundOrThrow(r.intent) }
            android.util.Log.i("LiveService", "start ignored while live: ${why ?: "late tap"}")
            return
        }
        if (pendingSaves.active) {
            runCatching {
                val saving = LiveNotifications.savingIso(this)
                if (Build.VERSION.SDK_INT >= 29) startForeground(LiveNotifications.ID_LIVE, saving,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
                else startForeground(LiveNotifications.ID_LIVE, saving)
            }
            if (why != null) getSystemService(NotificationManager::class.java)
                ?.notify(LiveNotifications.ID_EVENT, LiveNotifications.notStarted(this, why))
            return
        }
        val n = LiveNotifications.notStarted(this, why ?: "")
        runCatching {
            if (Build.VERSION.SDK_INT >= 29) startForeground(LiveNotifications.ID_EVENT, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
            else startForeground(LiveNotifications.ID_EVENT, n)
        }.onFailure { android.util.Log.w("LiveService", "promise start refused: ${it.javaClass.simpleName}") }
        if (Build.VERSION.SDK_INT >= 24) stopForeground(STOP_FOREGROUND_REMOVE) else @Suppress("DEPRECATION") stopForeground(true)
        android.util.Log.i("LiveService", "not started: ${why ?: "late tap"}")
        if (why != null) getSystemService(NotificationManager::class.java)
            ?.notify(LiveNotifications.ID_EVENT, LiveNotifications.notStarted(this, why))
    }

    private fun foregroundOrThrow(i: LiveIntent) {
        val n = LiveNotifications.live(this, summary(i))
        // Camera and microphone service types exist from API 30; below that the untyped call is the contract.
        if (Build.VERSION.SDK_INT >= 30) {
            var types = 0
            if (i.camera) types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
            if (i.mic) types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            if (i.returnOn) types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
            startForeground(LiveNotifications.ID_LIVE, n, types)
        } else startForeground(LiveNotifications.ID_LIVE, n)
    }

    private fun summary(i: LiveIntent): LiveSummary {
        val r = controller.mode as? LiveMode.Running
        val live = r?.live ?: true
        val now = SystemClock.elapsedRealtime()
        val liveRig = rig as? LiveRig
        val stopped = liveRig?.stopped()
        val camera = i.camera && liveRig?.liveVideoWanted() != false && stopped?.camera == null
        val mic = controller.micSending && stopped?.mic == null
        val silentMic = !i.camera && i.mic && (controller.muted || controller.inCall) && stopped?.mic == null
        val sending = when {
            !live -> Sending.NOTHING_LIVE
            rig?.sending == true && (camera || mic || silentMic) -> Sending.SENDING
            else -> Sending.NOT_SENDING
        }
        val facts = OffScreenFacts(sending, camera = camera, micOn = mic, micWanted = i.mic,
            muted = controller.muted, inCall = controller.inCall, iso = r?.iso ?: i.iso,
            notSendingS = offScreen.notSendingS(now), qualityLowered = lastStep != DeviceStep.FULL,
            isoUnavailable = liveRig?.isoRecording != true, isoNoPicture = liveRig?.isoStall == IsoStall.CAMERA)
        val since = System.currentTimeMillis() - (r?.let { now - it.sinceMs } ?: 0)
        return LiveSummary(facts, live, i.destination, stopPrompt.takeIf { controller.confirmingStop }, since, i.startedAtMs)
    }

    /** An activity showing the broadcast came on screen or left it (binding alone is not "on screen"). */
    internal fun screenVisible(on: Boolean) {
        visibleScreens = maxOf(0, visibleScreens + if (on) 1 else -1)
        val events = offScreen.visibility(visibleScreens > 0, (controller.mode as? LiveMode.Running)?.live == true)
        main.removeCallbacks(leftAlert)
        if (visibleScreens > 0) {
            // Back on screen: an away alert is stale; withdraw it (lead, run 51873903508: it covered the live screen).
            getSystemService(NotificationManager::class.java)?.cancel(LiveNotifications.ID_EVENT)
        } else if (OffScreenEvent.LEFT_WHILE_LIVE in events) {
            // A rotation, the shade or a dialog pauses the screen for a moment: alert only if it stays away.
            main.postDelayed(leftAlert, LEFT_ALERT_DELAY_MS)
        }
        post(events - OffScreenEvent.LEFT_WHILE_LIVE)
    }

    private val leftAlert = Runnable {
        if (visibleScreens == 0 && offScreen.shouldAlertLeft((controller.mode as? LiveMode.Running)?.live == true) && !appOnScreen()) {
            post(listOf(OffScreenEvent.LEFT_WHILE_LIVE))
        }
    }

    /** Another of the app's own screens (the library, sign-in) is not "left the app". */
    private fun appOnScreen(): Boolean = runCatching {
        val me = android.app.ActivityManager.RunningAppProcessInfo()
        android.app.ActivityManager.getMyMemoryState(me)
        me.importance == android.app.ActivityManager.RunningAppProcessInfo.IMPORTANCE_FOREGROUND
    }.getOrDefault(false)

    /** "Not sending for 4 min while you were away": read once by the screen that comes back. */
    internal fun takeAwayNoteMs(): Long? = offScreen.takeAwayNoteMs()

    /** [quiet]: rewording an alert already on screen, without a second cue. */
    private fun post(events: List<OffScreenEvent>, quiet: Boolean = false) {
        val r = controller.mode as? LiveMode.Running ?: return
        val nm = getSystemService(NotificationManager::class.java) ?: return
        for (e in events) {
            val s = summary(r.intent)
            if (!NotificationModel.applies(e, s.facts)) continue
            // An alert can never take the broadcast down (run 51904479070: a missing string killed the process).
            // On any failure: log the class only, and post the plain "still live" alert instead.
            val n = try { LiveNotifications.event(this, e, s, quiet) } catch (t: Throwable) {
                if (t is VirtualMachineError) throw t
                android.util.Log.w("LiveFault", "alert ${e.name} failed: ${t.javaClass.simpleName}")
                runCatching { LiveNotifications.fallbackEvent(this, s.live) }.getOrNull()
            } ?: continue
            lastEvent = e
            runCatching { nm.notify(LiveNotifications.ID_EVENT, n) }
                .onFailure { android.util.Log.w("LiveFault", "alert ${e.name} not posted: ${it.javaClass.simpleName}") }
        }
    }

    /** Stop live: an alert posted while live is withdrawn, or reworded if it still concerns the recording. */
    private fun retireLiveAlert() {
        val e = lastEvent ?: return
        lastEvent = null
        val nm = getSystemService(NotificationManager::class.java) ?: return
        val shown = nm.activeNotifications.any { it.id == LiveNotifications.ID_EVENT }
        val r = controller.mode as? LiveMode.Running
        if (shown && r != null && NotificationModel.applies(e, summary(r.intent).facts)) post(listOf(e), quiet = true)
        else nm.cancel(LiveNotifications.ID_EVENT)
    }

    private fun apply(effects: List<LiveEffect>) {
        // Other stop paths (in-app controls, shutdown, ISO stop) may retire the prompt too.
        if (stopPrompt != null && !controller.confirmingStop) clearStopPrompt()
        for (fx in effects) when (fx) {
            is LiveEffect.Persist -> {
                val freshStart = fx.intent.watchId != activeIntent?.watchId
                persistLive("intent") {
                    store.save(stampIntent(fx.intent)) {
                        // The old watchdog can finish after the UI clears the last outcome but before this save.
                        if (freshStart) OutcomeStore(outcomeFile(this)).clear()
                    }
                }
                WatchdogBinding.from(fx.intent)?.let { watch(it) }
            }
            // Cleared first, then unbound: the watchdog sees no intent and stays silent.
            LiveEffect.ClearIntent -> {
                activeBroadcast = false
                persistLive("intent clear") { store.clear() }
                watch(null)
            }
            is LiveEffect.StartMedia -> {
                clearStopPrompt()
                everSent = false; startedWallMs = fx.intent.startedAtMs
                activeIntent = fx.intent
                activeBroadcast = true
                getSystemService(NotificationManager::class.java)?.cancel(LiveNotifications.ID_ALERT)
                if (rig == null) rig = rigFactory?.invoke(applicationContext, fx.intent) { main.post { rigChanged() } }
                activeRig = rig
                displayRotated()
                // Audible on screen or off: a recording that stopped reaching storage or lost its picture is never silent (lead).
                (rig as? LiveRig)?.onIsoStalled = { reason -> main.post { post(listOf(when (reason) {
                    IsoStall.STORAGE -> OffScreenEvent.ISO_STALLED
                    IsoStall.CAMERA -> OffScreenEvent.ISO_NO_PICTURE
                })) } }
                (rig as? LiveRig)?.onIsoStartFailed = { reason -> main.post { apply(controller.on(LiveEvent.IsoStartFailed(reason))) } }
                (rig as? LiveRig)?.onIsoStorageFull = { main.post {
                    apply(controller.on(LiveEvent.IsoStorageFull))
                } }
                // A call can outlive a rig. Seed both microphone gates before start posts capture work;
                // the monitor only forwards subsequent call transitions.
                rig?.callActive(controller.inCall)
                rig?.micLive(controller.micSending)
                rig?.start(fx.intent); watchNetwork(); heartbeat(); monitor(); watchShutdown(true)
            }
            LiveEffect.StopLive -> { rig?.stopLive(); unwatchNetwork(); retireLiveAlert() }
            LiveEffect.StopIso -> (rig as? LiveRig)?.let { stopTake(it) } ?: rig?.stopIso()
            is LiveEffect.IsoFailure -> {
                android.util.Log.w("LiveService", "ISO failed: ${fx.reason}")
                if (!fx.terminal && controller.mode is LiveMode.Running) {
                    notifyLive()
                    lastEvent = if (fx.storageFull) OffScreenEvent.STORAGE_FULL else null
                    getSystemService(NotificationManager::class.java)?.notify(
                        LiveNotifications.ID_EVENT, LiveNotifications.isoFailed(this, fx))
                } else if (fx.terminal) terminalIsoFailure = fx
            }
            is LiveEffect.RecordOutcome -> {
                persistLive("outcome") { OutcomeStore(outcomeFile(this)).record(OutcomeRecord(fx.outcome,
                    startedWallMs, System.currentTimeMillis(), everSent,
                    fx.failure ?: if (everSent) null else rig?.failure)) }
                android.util.Log.i(ALERT_TAG, "outcome=${fx.outcome} sent=$everSent by=service")
            }
            // Opened by the activity that handled the tap; the service has nothing to start.
            is LiveEffect.OpenPreview -> {}
            is LiveEffect.RecordInterrupted -> {
                persistLive("outcome") { OutcomeStore(outcomeFile(this)).record(
                    OutcomeRecord.afterDeath(Outcome.INTERRUPTED, fx.intent, fx.intent.aliveAtMs)) }
                android.util.Log.i(ALERT_TAG, "outcome=${Outcome.INTERRUPTED} sent=${fx.intent.sent} by=late-tap")
            }
            is LiveEffect.MicLive -> rig?.micLive(fx.on)
            is LiveEffect.ReturnLive -> (rig as? LiveRig)?.returnOn(fx.on)
            is LiveEffect.Cue -> rig?.cue(fx.cue)
            is LiveEffect.PostInterrupted -> getSystemService(NotificationManager::class.java)
                ?.notify(LiveNotifications.ID_ALERT, LiveNotifications.interrupted(this, isoOnly = fx.isoOnly))
            LiveEffect.CancelInterrupted -> getSystemService(NotificationManager::class.java)?.cancel(LiveNotifications.ID_ALERT)
            LiveEffect.Locks -> acquireLocks()
            LiveEffect.ReleaseLocks -> if (!pendingSaves.active) releaseLocks() else {
                wifi?.let { if (it.isHeld) it.release() }; wifi = null
            }
            LiveEffect.Notify -> notifyLive()
            // Audible channel: nothing can send until they sign in. Tap: sign in, then straight back to live.
            is LiveEffect.SignInAlert -> getSystemService(NotificationManager::class.java)?.let { nm ->
                if (fx.on) nm.notify(LiveNotifications.ID_SIGNIN, LiveNotifications.signInNeeded(this))
                else nm.cancel(LiveNotifications.ID_SIGNIN)
            }
            LiveEffect.StopService -> {
                main.removeCallbacks(beat); main.removeCallbacks(monitorTick); main.removeCallbacks(leftAlert)
                watchShutdown(false)
                val stoppedRig = rig
                rig = null
                if (activeRig === stoppedRig) activeRig = null
                stoppedRig?.release()
                resetBroadcastMonitor()
                if (pendingSaves.active) runCatching {
                    getSystemService(NotificationManager::class.java)?.notify(
                        LiveNotifications.ID_LIVE, LiveNotifications.savingIso(this))
                }
                terminalIsoFailure?.also { failure ->
                    terminalIsoFailure = null
                    getSystemService(NotificationManager::class.java)?.notify(
                        LiveNotifications.ID_EVENT, LiveNotifications.isoFailed(this, failure))
                }
                stopSelfIfIdle()
            }
        }
        publish()
    }

    private fun publish() = listeners.toList().forEach { it(controller) }

    private fun resetBroadcastMonitor() {
        // A binding or an ISO save can keep this service alive. A new rig starts at FULL, and must
        // see the first heat/battery step even if it matches the stopped rig's last step.
        governor = DeviceGovernor()
        encoderLoad = EncoderLoad()
        lastStep = DeviceStep.FULL
        lastFacts = null
        storedBattery = -1 to false
        battery = BatteryWarning()
        offScreen = OffScreenTracker().apply { visibility(visibleScreens > 0, live = false) }
        if (lastEvent != null) getSystemService(NotificationManager::class.java)?.cancel(LiveNotifications.ID_EVENT)
        lastEvent = null
        lastRefused = null
        lastPerson = null
        lastOtherDevice = false
        lastOngoing = null
        lastDeviceLine = null
    }

    /** The rig changed (sending, supervisor notices): the session notice goes through the controller, never a stop. */
    private fun rigChanged() {
        (rig as? LiveRig)?.let { r ->
            val n = r.notices
            val held = n.any { it is studio.conspect.cast.tv.live.session.Notice.Person } || r.sessionLost
            // A refused picture or sound (lead: never sound only without saying so): an away alert once per change.
            val refused = n.filterIsInstance<studio.conspect.cast.tv.live.session.Notice.Refused>().firstOrNull()?.part
            if (refused != lastRefused) {
                lastRefused = refused
                if (refused != null && visibleScreens == 0) post(listOf(
                    if (refused == studio.conspect.cast.tv.live.session.RefusedPart.PICTURE) OffScreenEvent.PICTURE_REFUSED
                    else OffScreenEvent.SOUND_REFUSED))
            }
            // A person hold (each of the nine reasons) and another device holding the source: one away alert per change.
            val person = r.personHold
            if (person != lastPerson) {
                lastPerson = person
                if (person != null && visibleScreens == 0) post(listOf(NotificationModel.personEvent(person)))
            }
            val other = r.otherDevice
            if (other != lastOtherDevice) {
                lastOtherDevice = other
                if (other && visibleScreens == 0) post(listOf(OffScreenEvent.OTHER_DEVICE))
            }
            val signIn = studio.conspect.cast.tv.live.session.Notice.SignInNeeded in n && r.sessionLost
            apply(controller.on(LiveEvent.SessionNotice(held, signIn)))
        }
        notifyLive(); publish()
    }

    /**
     * Calls, heat and battery, polled once a second while running (cheap; no READ_PHONE_STATE). A call is the audio
     * mode IN_CALL or IN_COMMUNICATION set by another app (a VoIP call); our own capture never sets the mode.
     */
    private val monitorTick = object : Runnable {
        override fun run() {
            if (controller.mode !is LiveMode.Running) return
            val am = getSystemService(android.media.AudioManager::class.java)
            val mode = am?.mode ?: android.media.AudioManager.MODE_NORMAL
            val call = mode == android.media.AudioManager.MODE_IN_CALL || mode == android.media.AudioManager.MODE_IN_COMMUNICATION ||
                mode == android.media.AudioManager.MODE_RINGTONE
            if (call != controller.inCall) { rig?.callActive(call); apply(controller.on(if (call) LiveEvent.CallStarted else LiveEvent.CallEnded)) }
            val load = (rig as? LiveRig)?.takeVideoLoad()
            val facts = deviceFacts().copy(encoder = load?.let { (busy, offered) -> encoderLoad.second(busy, offered, lastStep) }
                ?: encoderLoad.floor)
            lastFacts = facts
            // Battery: warn at 15, 10 and 5 % unplugged, never stop (lead, #1070); the governor lowers the size.
            // On screen the banner says it; away, the alert does.
            battery.update(facts.batteryPercent, facts.charging)?.let { if (visibleScreens == 0) post(listOf(OffScreenEvent.BATTERY_LOW)) }
            if (facts.charging) getSystemService(NotificationManager::class.java)?.let { nm ->
                if (lastEvent == OffScreenEvent.BATTERY_LOW) { nm.cancel(LiveNotifications.ID_EVENT); lastEvent = null }
            }
            val level = facts.batteryPercent to facts.charging
            if (level != storedBattery && (facts.batteryPercent <= BatteryWarning.LEVELS.first() || storedBattery.first <= BatteryWarning.LEVELS.first())) {
                (controller.mode as? LiveMode.Running)?.let { r -> storedBattery = level
                    persistLive("intent battery") { store.save(r.intent.copy(iso = r.iso, sending = r.live, aliveAtMs = System.currentTimeMillis(),
                        sent = r.intent.sent || everSent, batteryPercent = level.first, charging = level.second)) } }
            }
            val step = governor.update(facts, SystemClock.elapsedRealtime())
            if (step != lastStep) { lastStep = step; (rig as? LiveRig)?.deviceStep(step); notifyLive() }
            // Evidence for the emulator's battery legs (lead: the level seen, the step chosen, the warning shown).
            val seen = DeviceLine.of(facts, step, battery.showing)
            if (seen != lastDeviceLine) { lastDeviceLine = seen; android.util.Log.i("LiveService", seen) }
            val r = controller.mode as? LiveMode.Running
            if (r?.live == true && rig?.sending == true && !everSent) {
                everSent = true
                // At once, not at the next heartbeat: a death a second later must still know this broadcast sent.
                persistLive("intent sent") { store.save(stampIntent(r.intent.copy(iso = r.iso, sending = r.live, sent = true))) }
            }
            val events = offScreen.tick(SystemClock.elapsedRealtime(), sending = r?.live == true && rig?.sending == true,
                inCall = controller.inCall, lowered = lastStep != DeviceStep.FULL, live = r?.live == true)
            if (events.isNotEmpty()) post(events)
            // Re-post only when what it says changes (sending state, the one-minute mark), not every second.
            r?.let { val now = NotificationModel.ongoing(summary(it.intent).facts); if (now != lastOngoing) notifyLive() }
            main.postDelayed(this, MONITOR_MS)
        }
    }

    private fun monitor() { main.removeCallbacks(monitorTick); main.post(monitorTick) }

    private fun readLiveIntent(label: String): LiveIntent? = try { store.load() } catch (e: Exception) {
        android.util.Log.w("LiveStorage", "$label intent read failed: ${e.javaClass.simpleName}")
        null
    }

    internal fun deviceFacts(): DeviceFacts {
        val pm = getSystemService(PowerManager::class.java)
        val thermal = if (Build.VERSION.SDK_INT >= 29) pm?.currentThermalStatus else null
        // The sticky ACTION_BATTERY_CHANGED, what BatteryService broadcasts (lead, run 51965818828: the capacity
        // property reads the health HAL directly, so 'dumpsys battery set level' never reached the governor, and the
        // emulator's battery legs passed without any step or warning). Same values on a phone.
        val b = runCatching { registerReceiver(null, android.content.IntentFilter(android.content.Intent.ACTION_BATTERY_CHANGED)) }.getOrNull()
        val level = b?.getIntExtra(android.os.BatteryManager.EXTRA_LEVEL, -1) ?: -1
        val scale = b?.getIntExtra(android.os.BatteryManager.EXTRA_SCALE, -1) ?: -1
        val (pct, charging) = BatteryLevel.of(level, scale,
            b?.getIntExtra(android.os.BatteryManager.EXTRA_PLUGGED, 0) ?: 0)
        // Lead: a phone that never reports a level is visible once (it reads as 100 %, so no battery step or warning).
        if (BatteryLevel.unknown(level, scale) && !batteryUnknownSaid) { batteryUnknownSaid = true; android.util.Log.i("LiveService", "battery unknown") }
        return DeviceFacts(thermal, pct, charging)
    }

    private var lastDeviceLine: String? = null
    private var batteryUnknownSaid = false
    internal val currentStep: DeviceStep get() = lastStep
    /** At the lowest size and the encoder still cannot keep up: the full rate is kept and the screen says so (#1156). */
    internal val encoderOverloaded: Boolean get() = encoderLoad.overloaded

    /** Keeps the persisted intent's wall clock fresh, so "tap to resume" knows how long ago the process died. */
    private val beat = object : Runnable {
        override fun run() {
            val r = controller.mode as? LiveMode.Running ?: return
            val f = lastFacts
            heartbeatWrite({ store.save(stampIntent(r.intent.copy(iso = r.iso, sending = r.live))) }, { main.postDelayed(this, HEARTBEAT_MS) })
        }
    }

    private fun heartbeat() { main.removeCallbacks(beat); main.post(beat) }

    /** Apply the same fresh liveness/battery metadata to interactive intent writes and periodic heartbeats. */
    private fun stampIntent(intent: LiveIntent): LiveIntent {
        val f = lastFacts
        if (f != null) storedBattery = f.batteryPercent to f.charging
        return LiveIntentHeartbeat.stamp(intent, System.currentTimeMillis(), f?.batteryPercent ?: -1,
            f?.charging ?: false, everSent && intent.startedAtMs == startedWallMs)
    }

    internal fun notifyLive() {
        val live = controller.mode as? LiveMode.Running ?: return
        val s = summary(live.intent)
        lastOngoing = NotificationModel.ongoing(s.facts)
        getSystemService(NotificationManager::class.java)?.notify(LiveNotifications.ID_LIVE, LiveNotifications.live(this, s))
    }

    private fun stopSelfIfIdle() {
        if (controller.mode is LiveMode.Running || pendingSaves.active) return
        // A newer startForegroundService request may still be queued in Android, not yet delivered here.
        // Never drop its foreground protection or cancel that start from an old publication callback.
        val id = latestStartId ?: return
        if (stopSelfResult(id)) {
            latestStartId = null
            if (Build.VERSION.SDK_INT >= 24) stopForeground(STOP_FOREGROUND_REMOVE)
        }
    }

    private fun acquireLocks() {
        if (wake == null) wake = getSystemService(PowerManager::class.java)
            ?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "conspect:live")?.apply { setReferenceCounted(false); acquire() }
        if (wifi == null) {
            val mode = if (Build.VERSION.SDK_INT >= 29) WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                else @Suppress("DEPRECATION") WifiManager.WIFI_MODE_FULL_HIGH_PERF
            wifi = (applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager)
                ?.createWifiLock(mode, "conspect:live")?.apply { setReferenceCounted(false); acquire() }
        }
    }

    private fun releaseLocks() {
        wake?.let { if (it.isHeld) it.release() }; wake = null
        wifi?.let { if (it.isHeld) it.release() }; wifi = null
    }

    private var networkWasLost = false
    private var awaitingValidation = false

    private fun watchNetwork() {
        if (netCallback != null) return
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                main.post {
                    // A different network, or any network after none: redial now instead of waiting out the backoff.
                    val changed = lastNetwork != network || networkWasLost
                    val first = lastNetwork == null && !networkWasLost
                    lastNetwork = network
                    networkWasLost = false
                    if (changed && !first) { awaitingValidation = true; rig?.networkChanged() }
                }
            }
            override fun onCapabilitiesChanged(network: Network, caps: android.net.NetworkCapabilities) {
                // Validated (internet confirmed) can come after onAvailable: dial again then, as the first may fail.
                if (caps.hasCapability(android.net.NetworkCapabilities.NET_CAPABILITY_VALIDATED)) main.post {
                    if (network == lastNetwork && awaitingValidation) { awaitingValidation = false; rig?.networkChanged() }
                }
            }
            override fun onLost(network: Network) {
                // The leg is marked down at once (lead: no "Sending" while nothing can arrive); a switch to another
                // network that is already up arrives as onAvailable and redials.
                main.post { if (network == lastNetwork) { networkWasLost = true; rig?.networkLost() } }
            }
        }
        cm.registerDefaultNetworkCallback(cb)
        netCallback = cb
    }

    private fun unwatchNetwork() {
        netCallback?.let { cb -> runCatching { getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(cb) } }
        netCallback = null; lastNetwork = null
    }
}

/**
 * The media side the service drives. Implementations own camera, mic, encoders, publisher, return player and ISO,
 * restart a failed part (encoder, camera, audio device) on their own, and report whether the engine says "Sending".
 */
internal interface MediaRig {
    val sending: Boolean
    /** The account (OIDC `sub`) this rig was built to send as; null for lab and test rigs. Never changes. */
    val accountOwner: String? get() = null
    fun start(intent: LiveIntent)
    fun stopLive()
    /** Closes the ISO file safely (moov written), keeping what was recorded. */
    fun stopIso()
    /** Why the camera or mic could not start, in plain words, or null (shown when a start never sent). */
    val failure: String? get() = null
    fun micLive(on: Boolean)
    /** A phone call holds the mic: the ISO records silence meanwhile. */
    fun callActive(on: Boolean) {}
    fun cue(cue: LiveCue)
    fun networkChanged()
    /** The default network is gone (onLost). */
    fun networkLost() {}
    fun trimMemory()
    fun release()
}
