package studio.conspect.cast.tv.live.ui

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.ComponentName
import android.content.Intent
import android.content.ServiceConnection
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.IBinder
import android.provider.Settings
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import studio.conspect.cast.tv.live.service.LiveIntent
import studio.conspect.cast.tv.live.service.LiveMode
import studio.conspect.cast.tv.live.service.LiveService
import studio.conspect.cast.tv.live.service.Outcome
import studio.conspect.cast.tv.live.service.OutcomeStore
import studio.conspect.cast.tv.live.service.Readiness
import studio.conspect.cast.tv.live.service.ReadinessProbe
import studio.conspect.cast.tv.live.service.LiveController
import kotlin.math.roundToInt

/**
 * The live screen (boards r4-05, r4-27): preview, state chip, readiness chip, info row and the five slots. The
 * broadcast belongs to [LiveService]; this activity only attaches. Leaving, locking or rotating changes nothing live,
 * and a recreated activity simply re-binds. Go live is one tap from here (a visible activity, as Android 14+
 * requires for camera and microphone foreground services).
 */
class LiveActivity : Activity() {
    companion object {
        const val EXTRA_ENGINE = "engine"
        /** Opened from "Sign in to keep sending": start sign-in; on success the running broadcast resumes itself. */
        const val EXTRA_SIGN_IN = "sign_in"
        private const val REQ_NOTIF = 43
        /** What a refused notification permission costs, said plainly (Go live). */
        const val NOTIFICATIONS_OFF = "If Android stops the broadcast, you will not be told until you open Conspect again, " +
            "and Stop will not be in the notification shade. Sending still works."
        const val EXTRA_OBJECT = "object"
        const val EXTRA_DESTINATION = "destination"
        private const val REQ_PERMS = 7
    }

    private var service: LiveService? = null
    private val listener: (LiveController) -> Unit = { runOnUiThread { render() } }
    private val conn = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {
            service = (binder as? LiveService.Local)?.service?.also {
                it.observe(listener)
                if (resumed) it.screenVisible(true)
            }
            render()
        }
        override fun onServiceDisconnected(name: ComponentName?) { service = null; render() }
    }
    private var resumed = false
    private var wantIso = false
    private var wantMic = true
    private var returnOn = true
    private var ended: EndReason? = null
    private var awayNote: String? = null
    private var chainAnswered = false

    private lateinit var root: FrameLayout
    private lateinit var chip: TextView
    private lateinit var pill: TextView
    private lateinit var readinessChip: TextView
    private lateinit var banner: TextView
    private lateinit var micRow: TextView
    private lateinit var meter: MeterView
    private lateinit var studioChip: TextView
    private lateinit var tally: TextView
    private var previewSurface: android.view.Surface? = null
    /** The meter repaints at 10 Hz while the screen is shown (the level is a volatile read, no binder call). */
    private val meterTick = object : Runnable {
        override fun run() { if (resumed) { paintMeter(); root.postDelayed(this, 100) } }
    }
    private lateinit var slots: LinearLayout

    private fun dp(v: Int) = (v * resources.displayMetrics.density).roundToInt()

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        wantIso = state?.getBoolean("iso") ?: false
        wantMic = state?.getBoolean("mic") ?: true
        returnOn = state?.getBoolean("return") ?: true
        build()
        // From "Sign in to keep sending": sign in now; the running broadcast resumes itself afterwards.
        if (state == null && intent.getBooleanExtra(EXTRA_SIGN_IN, false))
            startActivity(Intent(this, AccountActivity::class.java).putExtra(AccountActivity.EXTRA_RESUME, true))
        // Outcome of the last broadcast, shown once ("Stopped by you", "Ended: battery").
        when (OutcomeStore(LiveService.outcomeFile(this)).take()) {
            Outcome.ENDED_BATTERY -> ended = EndReason.BATTERY
            Outcome.STOPPED_BY_YOU -> awayNote = "Stopped by you"
            null -> {}
        }
    }

    override fun onSaveInstanceState(out: Bundle) {
        super.onSaveInstanceState(out)
        out.putBoolean("iso", wantIso); out.putBoolean("mic", wantMic); out.putBoolean("return", returnOn)
    }

    override fun onStart() {
        super.onStart()
        bindService(Intent(this, LiveService::class.java), conn, 0)
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        service?.screenVisible(true)
        service?.takeAwayNoteMs()?.let { awayNote = "Not sending for ${it / 60_000} min while you were away" }
        render()
        root.post(meterTick)
    }

    override fun onPause() {
        resumed = false
        val live = service?.state()?.mode is LiveMode.Running
        service?.screenVisible(false)
        // The first leave while live says once that the broadcast keeps going.
        if (live && ReadinessProbe.takeShownOnce(this, "first_leave")) shownOnce()
        super.onPause()
    }

    override fun onStop() {
        service?.unobserve(listener)
        runCatching { unbindService(conn) }
        service = null
        super.onStop()
    }

    // ---- view building -------------------------------------------------------------------------------------------

    private fun outline(fill: Int, stroke: Int, radius: Int) = GradientDrawable().apply {
        setColor(fill); cornerRadius = dp(radius).toFloat(); setStroke(dp(2), stroke)
    }

    private fun label(size: Float, color: Int = 0xffedf1f7.toInt(), bold: Boolean = false) = TextView(this).apply {
        setTextSize(TypedValue.COMPLEX_UNIT_SP, size); setTextColor(color)
        if (bold) setTypeface(Typeface.DEFAULT, Typeface.BOLD)
    }

    private fun build() {
        root = FrameLayout(this).apply { setBackgroundColor(0xff0a0c10.toInt()); fitsSystemWindows = true }
        // The preview is the live camera's own second target (LivePreview): exactly what is sent, never a second
        // camera. Before Go live the frame stays dark ("Camera starts when you go live").
        val preview = android.view.TextureView(this).apply {
            contentDescription = "Camera preview"
            surfaceTextureListener = object : android.view.TextureView.SurfaceTextureListener {
                override fun onSurfaceTextureAvailable(t: android.graphics.SurfaceTexture, w: Int, h: Int) {
                    t.setDefaultBufferSize(1280, 720)
                    previewSurface = android.view.Surface(t)
                    studio.conspect.cast.tv.live.service.LivePreview.set(previewSurface)
                }
                override fun onSurfaceTextureSizeChanged(t: android.graphics.SurfaceTexture, w: Int, h: Int) {}
                override fun onSurfaceTextureDestroyed(t: android.graphics.SurfaceTexture): Boolean {
                    // Detach from the camera first; the texture is released by the view after this returns.
                    if (studio.conspect.cast.tv.live.service.LivePreview.surface === previewSurface)
                        studio.conspect.cast.tv.live.service.LivePreview.set(null)
                    previewSurface?.release(); previewSurface = null
                    return true
                }
                override fun onSurfaceTextureUpdated(t: android.graphics.SurfaceTexture) {}
            }
        }
        root.addView(View(this).apply { setBackgroundColor(0xff1b2230.toInt()) }, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        root.addView(preview, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        val column = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        root.addView(column, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))

        val top = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(16), dp(12), dp(16), 0) }
        column.addView(top, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        // Board r4-05: studio name left, tally chip right, above the state chip.
        val bar = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
        studioChip = label(15f, bold = true).apply {
            background = outline(0xcc0a0c10.toInt(), 0xcc0a0c10.toInt(), 20); setPadding(dp(14), dp(8), dp(14), dp(8))
            text = intent.getStringExtra(EXTRA_DESTINATION) ?: "Studio"
        }
        tally = label(15f).apply {
            background = outline(0xcc0a0c10.toInt(), 0xff8a94a6.toInt(), 20); setPadding(dp(14), dp(8), dp(14), dp(8))
            text = "Tally unknown"; accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        bar.addView(studioChip)
        bar.addView(View(this), LinearLayout.LayoutParams(0, 1, 1f))
        bar.addView(tally)
        top.addView(bar, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { bottomMargin = dp(10) })
        val chipRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER
            minimumHeight = dp(48); setPadding(dp(16), dp(6), dp(16), dp(6))
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        chip = label(17f, bold = true)
        pill = label(15f, 0xff0a0c10.toInt(), true).apply {
            background = outline(0xffffc05b.toInt(), 0xffffc05b.toInt(), 20); setPadding(dp(10), dp(4), dp(10), dp(4))
        }
        chipRow.addView(chip)
        chipRow.addView(pill, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply { marginStart = dp(10) })
        top.addView(chipRow, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        readinessChip = label(15f, 0xffffc05b.toInt(), true).apply {
            background = outline(0xcc0a0c10.toInt(), 0xffffc05b.toInt(), 24)
            setPadding(dp(14), dp(8), dp(14), dp(8)); minHeight = dp(48); gravity = Gravity.CENTER_VERTICAL
            setOnClickListener { readiness() }
        }
        top.addView(readinessChip, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply { topMargin = dp(10) })

        column.addView(View(this), LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
        banner = label(15f, bold = true).apply {
            background = outline(0xe60a0c10.toInt(), 0xffffc05b.toInt(), 14)
            setPadding(dp(14), dp(10), dp(14), dp(10)); gravity = Gravity.CENTER
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        column.addView(banner, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { setMargins(dp(16), 0, dp(16), dp(8)) })

        val bottom = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL; setBackgroundColor(0xff0a0c10.toInt())
            setPadding(dp(12), dp(8), dp(12), dp(16)) // 16 dp clearance above the gesture area
        }
        column.addView(bottom, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        micRow = label(14f).apply { minHeight = dp(40); gravity = Gravity.CENTER_VERTICAL }
        meter = MeterView(this, studio.conspect.cast.tv.live.service.MicLevel.STEPS)
        val micLine = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
        micLine.addView(micRow, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
        micLine.addView(meter, LinearLayout.LayoutParams(dp(120), dp(24)).apply { leftMargin = dp(16) })
        bottom.addView(micLine, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        slots = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER }
        bottom.addView(slots, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        setContentView(root)
    }

    // ---- state ---------------------------------------------------------------------------------------------------

    private var micLabel = "Phone mic"

    /** "Phone mic ▮▮▮▮▮▯▯▯" (8 segments); dimmed when not sent for live, as on the board. */
    private fun paintMeter() {
        if (!::micRow.isInitialized) return
        val lvl = (service?.rig as? studio.conspect.cast.tv.live.service.LiveRig)?.micLevel ?: 0
        val n = studio.conspect.cast.tv.live.service.MicLevel.STEPS
        micRow.text = micLabel
        meter.level = lvl
        meter.dim = service?.state()?.let { !it.micSending } ?: true
        micRow.contentDescription = "$micLabel, level $lvl of $n"
    }

    private fun facts(): ScreenFacts {
        val c = service?.state()
        val r = c?.mode as? LiveMode.Running
        val phase = when {
            r == null || !r.live -> LivePhase.IDLE
            service?.rig?.sending == true -> LivePhase.SENDING
            service?.everSent == true -> LivePhase.NOT_SENDING
            else -> LivePhase.CONNECTING
        }
        val rows = Readiness.rows(ReadinessProbe.facts(this, wantCamera = true, wantMic = wantMic, wantIso = wantIso))
        return ScreenFacts(phase, camera = r?.intent?.camera ?: true, micWanted = r?.intent?.mic ?: wantMic,
            muted = c?.muted == true, inCall = c?.inCall == true, iso = r?.iso ?: false,
            returnOn = r?.intent?.returnOn ?: returnOn, readiness = rows, ended = if (r == null) ended else null,
            fontScale = resources.configuration.fontScale)
    }

    private fun render() {
        if (!::slots.isInitialized) return
        val f = facts()
        val s = LiveScreenModel.screen(f)
        chip.text = s.chip.text
        val chipRow = chip.parent as View
        chipRow.background = when (s.chip.style) {
            ChipStyle.FILLED -> outline(0xffedf1f7.toInt(), 0xffedf1f7.toInt(), 24)
            ChipStyle.OUTLINED -> outline(0xcc0a0c10.toInt(), 0xffedf1f7.toInt(), 24)
            ChipStyle.WARNING -> outline(0xcc0a0c10.toInt(), 0xffff7e7e.toInt(), 24)
        }
        chip.setTextColor(if (s.chip.style == ChipStyle.FILLED) 0xff0a0c10.toInt() else 0xffedf1f7.toInt())
        pill.visibility = if (s.chip.pill != null) View.VISIBLE else View.GONE
        pill.text = s.chip.pill
        readinessChip.visibility = if (s.readinessChip != null) View.VISIBLE else View.GONE
        readinessChip.text = s.readinessChip?.let { "⚠  $it ›" }
        // The sign-in chain ends 30 days after sign-in (server rule): said in the last days, never a stop.
        val note = s.banner ?: awayNote ?: studio.conspect.cast.tv.live.service.LiveConnection.chain()?.text
        banner.visibility = if (note != null) View.VISIBLE else View.GONE
        banner.text = note
        micLabel = s.micLabel
        paintMeter()
        slots.removeAllViews()
        for (b in s.buttons) slots.addView(slot(b), LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
    }

    private fun slot(b: studio.conspect.cast.tv.live.ui.Button): View {
        val cell = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER_HORIZONTAL }
        val size = dp(64)
        val control: View = if (b.hold) HoldButton(this, if (b.slot == Slot.STOP_LIVE) 0xffff7e7e.toInt() else 0xffedf1f7.toInt(),
            onHeld = { held(b.slot) }, onAccessibleClick = { confirm(b.slot) }).apply {
            glyph = if (b.slot == Slot.STOP_ISO) HoldButton.Glyph.STOP_ISO else HoldButton.Glyph.STOP_LIVE
            contentDescription = b.label
        } else Button(this).apply {
            isAllCaps = false; text = ""
            contentDescription = b.label; isEnabled = b.enabled
            background = when {
                b.slot == Slot.GO_LIVE -> outline(0xff6aa6ff.toInt(), 0xff6aa6ff.toInt(), 40)
                b.amber -> outline(0x33ffc05b, 0xffffc05b.toInt(), 40)
                else -> outline(0xff181d27.toInt(), 0xff363f4d.toInt(), 40)
            }
            setOnClickListener { tap(b.slot) }
        }
        cell.addView(control, LinearLayout.LayoutParams(size, size))
        cell.addView(label(13f, if (b.amber) 0xffffc05b.toInt() else 0xffedf1f7.toInt(), true).apply {
            text = b.label; gravity = Gravity.CENTER; importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply { topMargin = dp(6) })
        return cell
    }

    // ---- actions -------------------------------------------------------------------------------------------------

    private fun tap(slot: Slot) {
        when (slot) {
            Slot.GO_LIVE -> goLive()
            Slot.MIC -> if (service?.state()?.mode is LiveMode.Running) service?.toggleMute() else { wantMic = !wantMic; render() }
            Slot.RECORD_ISO -> { wantIso = !wantIso; render() }
            Slot.RETURN -> { returnOn = !returnOn; render() }
            Slot.SWITCH, Slot.GOING_LIVE, Slot.STOP_LIVE, Slot.STOP_ISO -> {}
        }
    }

    private fun held(slot: Slot) {
        when (slot) {
            Slot.STOP_LIVE -> service?.stopLive()
            Slot.STOP_ISO -> startService(Intent(this, LiveService::class.java).setAction(LiveService.ACTION_STOP_ISO))
            else -> {}
        }
    }

    /** Assistive technology cannot hold: it gets a plain confirm, with Keep sending as the default. */
    private fun confirm(slot: Slot) {
        val live = slot == Slot.STOP_LIVE
        AlertDialog.Builder(this)
            .setTitle(if (live) "Stop live now?" else "Stop recording now?")
            .setMessage(if (live) (if (service?.state()?.mode.let { it is LiveMode.Running && it.iso }) "Recording continues." else "Nothing more is sent.")
                else "The take is saved. Live continues.")
            .setPositiveButton(if (live) "Stop live now" else "Stop recording") { _, _ -> held(slot) }
            .setNegativeButton(if (live) "Keep sending" else "Keep recording", null)
            .show()
    }

    private fun goLive() {
        val missing = buildList {
            if (checkSelfPermission(Manifest.permission.CAMERA) != android.content.pm.PackageManager.PERMISSION_GRANTED) add(Manifest.permission.CAMERA)
            if (wantMic && checkSelfPermission(Manifest.permission.RECORD_AUDIO) != android.content.pm.PackageManager.PERMISSION_GRANTED) add(Manifest.permission.RECORD_AUDIO)
            if (Build.VERSION.SDK_INT >= 33 && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != android.content.pm.PackageManager.PERMISSION_GRANTED)
                add(Manifest.permission.POST_NOTIFICATIONS)
        }
        if (missing.any { it != Manifest.permission.POST_NOTIFICATIONS }) {
            // Camera and mic are asked at the tap; the tap still counts once they are granted.
            requestPermissions(missing.toTypedArray(), REQ_PERMS); return
        }
        if (missing.isNotEmpty() && !notificationsAnswered) {
            // Asked at the tap, before going live: the interrupted alert and the shade's Stop depend on it.
            requestPermissions(missing.toTypedArray(), REQ_NOTIF); return
        }
        val chain = studio.conspect.cast.tv.live.service.LiveConnection.chain()
        if (chain != null && chain.nearForGoLive && !chainAnswered) {
            AlertDialog.Builder(this)
                .setMessage("${chain.text}\nA broadcast that is running keeps sending; after the limit it cannot reconnect until you sign in.")
                .setPositiveButton("Go live") { _, _ -> chainAnswered = true; goLive() }
                .setNegativeButton("Not now", null).show()
            return
        }
        ended = null; awayNote = null
        val engine = intent.getStringExtra(EXTRA_ENGINE) ?: return
        val obj = intent.getStringExtra(EXTRA_OBJECT) ?: return
        // The real rig from the connected flow's open session. Without one (signed out, process restarted) nothing
        // can send: say so instead of starting a broadcast that cannot reach the studio.
        if (LiveService.rigFactory == null && !studio.conspect.cast.tv.live.service.LiveConnection.installFor(engine, obj)) {
            AlertDialog.Builder(this).setMessage("Connect to the studio again to go live.")
                .setPositiveButton("Connect") { _, _ -> startActivity(Intent(this, AccountActivity::class.java)); finish() }
                .setNegativeButton("Not now", null).show()
            return
        }
        val i = LiveIntent(engine, obj, camera = true, mic = wantMic, iso = wantIso, returnOn = returnOn,
            startedAtMs = System.currentTimeMillis(), destination = intent.getStringExtra(EXTRA_DESTINATION))
        val svc = Intent(this, LiveService::class.java).setAction(LiveService.ACTION_START).putExtra(LiveService.EXTRA_INTENT, i.toJson())
        if (Build.VERSION.SDK_INT >= 26) startForegroundService(svc) else startService(svc)
        bindService(Intent(this, LiveService::class.java), conn, 0)
        if (ReadinessProbe.takeShownOnce(this, "first_check")) shownOnce()
    }

    override fun onRequestPermissionsResult(code: Int, permissions: Array<out String>, results: IntArray) {
        super.onRequestPermissionsResult(code, permissions, results)
        if (code == REQ_PERMS && results.isNotEmpty() && results.all { it == android.content.pm.PackageManager.PERMISSION_GRANTED }) goLive()
        else if (code == REQ_NOTIF) {
            if (results.isNotEmpty() && results.all { it == android.content.pm.PackageManager.PERMISSION_GRANTED }) {
                notificationsAnswered = true; goLive()
            } else notificationsRefused()
        }
        else render()
    }

    /** Answered once per screen: a refusal is not asked again on every Go live (Android would refuse silently anyway). */
    private var notificationsAnswered = false

    /**
     * Notifications refused: say plainly what that costs, then let the person choose. The broadcast itself works
     * (a foreground service runs without the permission), but nothing can tell them it stopped.
     */
    private fun notificationsRefused() {
        AlertDialog.Builder(this)
            .setTitle("Notifications are off")
            .setMessage(NOTIFICATIONS_OFF)
            .setPositiveButton("Go live anyway") { _, _ -> notificationsAnswered = true; goLive() }
            .setNeutralButton("Open settings") { _, _ ->
                runCatching { startActivity(Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, packageName)) }
            }
            .setNegativeButton("Not now", null)
            .show()
    }

    private fun shownOnce() {
        AlertDialog.Builder(this).setMessage(ReadinessList.SHOWN_ONCE).setPositiveButton("Got it", null).show()
    }

    // ---- readiness list (opened from the chip) -------------------------------------------------------------------

    private fun readiness() {
        val rows = Readiness.rows(ReadinessProbe.facts(this, wantCamera = true, wantMic = wantMic, wantIso = wantIso))
        val (check, ok) = ReadinessList.items(rows)
        val body = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(20), dp(12), dp(20), dp(16)) }
        val scroll = ScrollView(this).apply { addView(body) }
        val dialog = AlertDialog.Builder(this).setTitle("Before a long broadcast").setView(scroll)
            .setPositiveButton("Back to preview", null).create()
        body.addView(label(13f, 0xffbec6d3.toInt(), true).apply { text = "TO CHECK · ${check.size}" })
        for (item in check) {
            body.addView(label(17f, bold = true).apply { text = item.title }, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { topMargin = dp(14) })
            item.state?.let { body.addView(label(15f, 0xffffc05b.toInt()).apply { text = "⚠  $it" }) }
            item.why?.let { body.addView(label(15f, 0xffbec6d3.toInt()).apply { text = it }) }
            for ((fix, text) in item.fixes) body.addView(Button(this).apply {
                isAllCaps = false; this.text = text; minHeight = dp(48)
                setOnClickListener { fix(fix); dialog.dismiss(); render() }
            }, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { topMargin = dp(6) })
        }
        body.addView(label(13f, 0xffbec6d3.toInt(), true).apply { text = "OK · ${ok.size}" },
            LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { topMargin = dp(20) })
        for (item in ok) body.addView(label(15f).apply { text = "✓  ${item.title}" + (item.state?.let { " · $it" } ?: "") },
            LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { topMargin = dp(8) })
        dialog.show()
    }

    private fun fix(f: Fix) {
        when (f) {
            Fix.GRANT_CAMERA -> requestPermissions(arrayOf(Manifest.permission.CAMERA), 0)
            Fix.GRANT_MIC -> requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), 0)
            Fix.GRANT_NOTIFICATIONS -> if (Build.VERSION.SDK_INT >= 33) requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 0)
            Fix.ALLOW_BACKGROUND -> if (Build.VERSION.SDK_INT >= 23) runCatching {
                @android.annotation.SuppressLint("BatteryLife")
                val i = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:$packageName"))
                startActivity(i)
            }
            Fix.DATA_SAVER -> if (Build.VERSION.SDK_INT >= 24) runCatching {
                startActivity(Intent(Settings.ACTION_IGNORE_BACKGROUND_DATA_RESTRICTIONS_SETTINGS, Uri.parse("package:$packageName")))
            }
            Fix.OPEN_GUIDE -> runCatching {
                startActivity(Intent(Intent.ACTION_VIEW, Uri.parse("https://dontkillmyapp.com/" + Build.MANUFACTURER.lowercase())))
            }
            Fix.MARK_DONE -> ReadinessProbe.markMakerDone(this)
            Fix.NONE -> {}
        }
    }
}
