package studio.conspect.cast.tv.iso.ui

import android.Manifest.permission.CAMERA
import android.Manifest.permission.RECORD_AUDIO
import android.app.Activity
import android.app.KeyguardManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.os.SystemClock
import android.provider.Settings
import android.text.format.Formatter
import android.view.KeyEvent
import android.view.View
import android.view.WindowManager
import android.widget.TextView
import studio.conspect.cast.tv.iso.IsoCapacity
import studio.conspect.cast.tv.iso.IsoController
import studio.conspect.cast.tv.iso.IsoOutcome
import studio.conspect.cast.tv.iso.IsoState
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.LocalIsoPreview
import java.util.Locale

/** No intent extras or saved state can confer camera or recording consent. */
class IsoActivity : Activity() {
    private val controller by lazy { IsoController.get(applicationContext) }
    private val power by lazy { getSystemService(PowerManager::class.java) }
    private val lock by lazy { getSystemService(KeyguardManager::class.java) }
    private var resumed = false
    private var microphone = false
    private var cameraId: String? = null
    private var capture: Capture? = null
    private var unsubscribe: (() -> Unit)? = null
    private var denied = false
    private var notice = ""
    private var setup = true
    private val screenOff = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action == Intent.ACTION_SCREEN_OFF) capture?.interrupt()
        }
    }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        val filter = IntentFilter(Intent.ACTION_SCREEN_OFF)
        if (Build.VERSION.SDK_INT >= 33) registerReceiver(screenOff, filter, RECEIVER_NOT_EXPORTED)
        else registerReceiver(screenOff, filter)
        // A recreated activity may observe finalization, never revive the old capture.
        setup = !controller.state.active && (state?.getBoolean("result") != true || controller.state.outcome == null)
        unsubscribe = controller.observe { status ->
            val take = capture
            when {
                take?.sent == true -> take.recordState(status)
                take != null -> Unit
                status.active -> {
                    setup = false
                    IsoViews(this).apply {
                        header(status.message)
                        primary("Stop recording", !status.stopping, RED) { controller.stop() }
                        show()
                    }
                }
                !setup && status.outcome != null -> showResult(status)
            }
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putBoolean("result", !setup || capture?.sent == true)
        super.onSaveInstanceState(outState)
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        controller.permissionsChanged()
        if (setup && capture == null) showSetup()
    }

    override fun onPause() {
        resumed = false
        capture?.interrupt()
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus) capture?.interrupt()
    }

    override fun onDestroy() {
        unregisterReceiver(screenOff)
        // Retain the observer only until a recorder that owns our Surface has closed.
        if (capture?.sent != true) unsubscribe?.invoke()
        super.onDestroy()
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (event.repeatCount > 0 && event.keyCode in setOf(KeyEvent.KEYCODE_ENTER,
                KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.KEYCODE_NUMPAD_ENTER, KeyEvent.KEYCODE_SPACE)) return true
        return super.dispatchKeyEvent(event)
    }

    private fun unlocked() = power?.isInteractive == true && lock?.isKeyguardLocked == false
    private fun foreground() = resumed && hasWindowFocus() && !isFinishing && !isDestroyed && unlocked() &&
        (Build.VERSION.SDK_INT < 24 || !isInPictureInPictureMode)
    private fun granted(name: String) = checkSelfPermission(name) == PERMISSION_GRANTED
    private fun missing() = when {
        !granted(CAMERA) -> CAMERA
        microphone && !granted(RECORD_AUDIO) -> RECORD_AUDIO
        else -> null
    }

    override fun onRequestPermissionsResult(code: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(code, permissions, grantResults)
        if (code != 860) return
        denied = grantResults.singleOrNull() != PERMISSION_GRANTED
        notice = if (denied) "Access denied. Check Settings or change your setup. Nothing has started."
            else "Access granted. Tap Preview camera to continue."
        if (resumed && capture == null) showSetup()
    }

    private fun library() {
        setup = true
        notice = ""
        startActivity(Intent().setClassName(this, "studio.conspect.cast.tv.iso.library.IsoLibraryActivity"))
    }

    private fun freeSpace(bytes: Long?, audio: Boolean, budget: Long? = bytes): String {
        val free = if (bytes == null || bytes < 0) "Storage unavailable"
            else Formatter.formatShortFileSize(this, bytes) + " free"
        return "$free   ·   ${estimate(budget, audio)}"
    }

    private fun showSetup() {
        setup = true
        val lenses = availableLenses(this)
        val views = IsoViews(this)
        with(views) {
            header("Camera", "Recordings", ::library)
            mode()
            if (lenses.isNotEmpty()) {
                val index = lenses.indexOfFirst { it.id == cameraId }.coerceAtLeast(0)
                cameraId = lenses[index].id
                cameras(lenses.map { it.name }, index) { cameraId = lenses[it].id }
            } else text(content, "No camera detected. Check camera access or connect a camera.", AMBER)
            fun updateAction() {
                val label = when (missing()) {
                    CAMERA -> "Allow camera access"
                    RECORD_AUDIO -> "Allow microphone access"
                    else -> "Preview camera"
                }
                primary(label, lenses.isNotEmpty() || !granted(CAMERA)) {
                    if (!foreground() || capture != null) return@primary
                    val permission = missing()
                    if (permission != null) {
                        requestPermissions(arrayOf(permission), 860)
                        return@primary
                    }
                    val lens = lenses.firstOrNull { it.id == cameraId } ?: return@primary
                    if (controller.busy) {
                        notice = "Recordings are busy. Try again when the current operation finishes."
                        showSetup()
                        return@primary
                    }
                    val next = Capture(lens, microphone)
                    if (next.gate.openPreview(foreground(), missing() == null)) {
                        capture = next
                        notice = ""
                        next.mount()
                    }
                }
            }
            val available = runCatching { noBackupFilesDir.usableSpace }.getOrNull()
            lateinit var capacity: TextView
            mic(microphone) {
                microphone = it
                capacity.text = freeSpace(available, it)
                updateAction()
            }
            val privacy = card(content)
            text(privacy, "Private on this device", WHITE, 18, true, 0)
            text(privacy, "720p   ·   30 fps   ·   H.264", gap = 8)
            capacity = text(privacy, freeSpace(available, microphone), gap = 2)
            text(content, "Camera access is needed for preview.\nNothing records until you press Start.", gap = 18)
            if (notice.isNotEmpty()) text(content, notice, if (denied) AMBER else BLUE)
            if (denied && missing() != null) button(content, "Open settings") {
                startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:$packageName")))
            }
            updateAction()
            showSetupColumn()
        }
    }

    private fun showResult(state: IsoState) {
        setup = false
        microphone = false
        val saved = state.outcome == IsoOutcome.SAVED
        val partial = state.outcome == IsoOutcome.INTERRUPTED
        val take = state.clipId?.let { "Take ${it.take(8).uppercase(Locale.ROOT)}" }
        IsoViews(this).apply {
            header(if (saved) "Recording saved" else "Recording stopped", "Recordings", ::library)
            val summary = card(content, if (saved) 0xff112b21.toInt() else 0xff302419.toInt())
            text(summary, if (saved) "✓  $take saved on this device" else state.message,
                if (saved) GREEN else AMBER, 18, true, 0)
            if (partial) text(content, "$take is incomplete. Review the playable part in Recordings.")
            text(content, "Camera and microphone are off. Nothing is shared or uploaded.")
            if (saved || partial) button(content, "View recordings", action = ::library)
            primary("Set up another take") { notice = ""; showSetup() }
            show()
        }
    }

    private inner class Capture(val lens: Lens, val audio: Boolean) {
        val gate = LocalConsent()
        private val views = IsoViews(this@IsoActivity, split = true)
        private val clock = views.recordingBanner().second
        private val banner = clock.parent as View
        private var bars: PeakBars? = null
        private lateinit var warning: TextView
        private var lowAnnounced = false
        private var lastSecond = -1L
        private var preview: LocalIsoPreview? = null
        private lateinit var texture: IsoPreview
        private lateinit var title: TextView
        private lateinit var status: TextView
        private lateinit var space: TextView
        private lateinit var audioInfo: TextView
        private var edit: View? = null
        var sent = false
            private set

        fun mount() = with(views) {
            // Protect the entire lifetime of the live texture, including handoff and teardown.
            window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
            title = header("Opening camera")
            status = text(details, "Preview only   ·   Not recording", BLUE, 18, true)
            texture = IsoPreview(this@IsoActivity, lens, { surface ->
                if (!gate.surfaceReady() || !foreground() || missing() != null) {
                    interrupt()
                } else {
                    preview = LocalIsoPreview.startFromLocalAction(applicationContext, lens.id, surface,
                        { gate.enabled && unlocked() }, {
                            if (gate.live()) {
                                title.text = "Ready to record"
                                primary("Start recording") { start() }
                            }
                        }, ::finishedPreview)
                }
            }, ::interrupt)
            add(content, texture, 16)
            val info = card(details)
            text(info, "${lens.name} camera   ·   720p   ·   30 fps   ·   H.264", WHITE, 16, true, 0)
            space = text(info, freeSpace(runCatching { noBackupFilesDir.usableSpace }.getOrNull(), audio), WHITE)
            audioInfo = text(info, if (audio) "Mic on at Start" else "Mic off   ·   No audio track")
            if (audio) {
                bars = add(info, PeakBars(this@IsoActivity))
                text(info, "To turn off audio, stop and start a new take with the microphone off.")
            }
            warning = text(details, "Low storage. Recording will stop soon to save the file.", AMBER, 16, true)
            warning.visibility = View.GONE
            text(content, "This device only   ·   Not sharing", WHITE, 16, true, 18)
            text(content, "Locking the screen or leaving Camera stops recording.")
            edit = button(details, "Edit setup") { interrupt() }
            primary("Opening camera…", false) {}
            show()
        }

        private fun start() {
            if (!foreground() || missing() != null) return interrupt()
            if (!gate.start(controller.busy)) {
                if (controller.busy) title.text = "Recordings busy. Tap Start again later."
                return
            }
            edit?.visibility = View.GONE
            title.text = "Starting…"
            views.primary("Stop recording", color = RED) { interrupt() }
            preview?.stop()
        }

        private fun finishedPreview(reason: IsoReason) {
            preview = null
            val surface = texture.output
            val before = controller.state
            // Snapshot the attached preview's display before asynchronous storage and camera work.
            val rotation = texture.display?.rotation
            if (reason == IsoReason.STOPPED && surface?.isValid == true && rotation != null &&
                gate.handoff(foreground(), missing() == null, controller.busy)) {
                // start() publishes synchronously on main, or returns unchanged if declined.
                // Ignore its initial observer callback until we know this Surface has an owner.
                controller.start(lens.id, audio, { gate.enabled && unlocked() }, surface, rotation)
                val after = controller.state
                if (after !== before) {
                    sent = after.active
                    recordState(after)
                    return
                }
            }
            notice = when (reason) {
                IsoReason.ERROR -> "Preview unavailable. Check camera access and 720p support."
                IsoReason.PERMISSION_LOST -> "Camera access lost. Check Settings and try again."
                IsoReason.STOPPED -> "Recording did not start. Preview again to retry."
                else -> "Preview closed. Nothing was recorded."
            }
            close()
            if (resumed && !isDestroyed && !isFinishing) showSetup()
        }

        fun interrupt() {
            if (!gate.enabled) return
            gate.revoke()
            when {
                sent -> controller.foregroundLost()
                preview != null -> preview?.foregroundLost()
                else -> finishedPreview(IsoReason.FOREGROUND_LOST)
            }
        }

        private val timer = object : Runnable {
            override fun run() {
                val state = controller.state
                val start = state.startedAtMillis ?: return
                if (!state.recording || capture !== this@Capture || !gate.enabled) return
                val s = (SystemClock.elapsedRealtime() - start).coerceAtLeast(0L) / 1000
                if (s != lastSecond) {
                    lastSecond = s
                    clock.text = String.format(Locale.ROOT, "%02d:%02d:%02d", s / 3600, s / 60 % 60, s % 60)
                    val storage = controller.freshStorage()
                    val low = storage != null && IsoCapacity.secondsLeft(storage.budgetBytes, audio) < 60
                    space.text = freeSpace(storage?.freeBytes, audio, storage?.budgetBytes)
                    space.setTextColor(if (low) AMBER else WHITE)
                    warning.visibility = if (low) View.VISIBLE else View.GONE
                    if (low && !lowAnnounced) {
                        lowAnnounced = true
                        @Suppress("DEPRECATION") // One announcement only, never move keyboard focus.
                        warning.announceForAccessibility(warning.text)
                    }
                }
                if (audio) {
                    val peak = controller.latestPeak()
                    bars?.update(peak)
                    audioInfo.text = if (peak != null) "Mic on   ·   Relative peak $peak" else "Mic on   ·   Level unavailable"
                }
                status.postDelayed(this, if (audio) 250 else 1000)
            }
        }

        fun recordState(state: IsoState) = with(views) {
            if (!state.active) {
                close()
                if (isDestroyed) unsubscribe?.invoke() else if (!isFinishing) showResult(state)
                return@with
            }
            if (isDestroyed || isFinishing) return@with
            title.text = "${lens.name} camera"
            banner.visibility = if (state.recording) View.VISIBLE else View.GONE
            status.visibility = if (state.recording) View.GONE else View.VISIBLE
            status.text = state.message
            if (!state.recording) {
                warning.visibility = View.GONE
                bars?.update(null)
                if (audio) audioInfo.text = if (state.stopping) "Microphone stopping" else "Microphone selected"
            }
            texture.keepScreenOn = !state.stopping
            status.removeCallbacks(timer)
            if (state.recording) timer.run()
            primary(if (state.stopping) state.message else "Stop recording", !state.stopping, RED) { controller.stop() }
            top()
        }

        private fun close() {
            gate.revoke()
            status.removeCallbacks(timer)
            if (!isDestroyed) {
                bars?.update(null)
                texture.keepScreenOn = false
                texture.visibility = View.INVISIBLE
            }
            texture.retire()
            capture = null
            if (!isDestroyed && !isFinishing) {
                window.decorView.postOnAnimation {
                    if (capture == null && !isDestroyed && !isFinishing && !texture.isAttachedToWindow) {
                        window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
                    }
                }
            }
        }
    }
}
