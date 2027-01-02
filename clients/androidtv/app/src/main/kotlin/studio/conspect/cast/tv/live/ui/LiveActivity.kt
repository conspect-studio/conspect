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
import studio.conspect.cast.tv.live.service.CheckRow
import studio.conspect.cast.tv.live.service.LiveIntent
import studio.conspect.cast.tv.live.service.LiveMode
import studio.conspect.cast.tv.live.service.LiveService
import studio.conspect.cast.tv.live.service.Outcome
import studio.conspect.cast.tv.live.service.OutcomeNote
import studio.conspect.cast.tv.live.service.OutcomeStore
import studio.conspect.cast.tv.live.service.Readiness
import studio.conspect.cast.tv.live.service.ReadinessProbe
import studio.conspect.cast.tv.live.service.Ask
import studio.conspect.cast.tv.live.service.PermissionAsk
import studio.conspect.cast.tv.live.service.LiveController
import kotlin.math.roundToInt
import studio.conspect.cast.tv.R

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
        const val EXTRA_INTERRUPTED = "interrupted"
        private const val REQ_NOTIF = 43
        /** What a refused notification permission costs, said plainly (Go live). */
        const val NOTIFICATIONS_OFF = "If Android stops the broadcast, you will not be told until you open Conspect again, " +
            "and Stop will not be in the notification shade. Sending still works."
        const val EXTRA_OBJECT = "object"
        const val EXTRA_DESTINATION = "destination"
        private const val REQ_PERMS = 7
        /** A readiness row's Allow: the list opens again with the answer read. */
        private const val REQ_FIX = 44
        /** Where the settings are when no settings page opens (lead, #1070). */
        const val SETTINGS_PATH = "Open Settings > Apps > Conspect to change this."
        private const val BG = 0xff0a0c10.toInt()
        private const val PANEL = 0xff1b2230.toInt()
        private const val SCRIM = 0xcc0a0c10.toInt()
        private const val WHITE = 0xffedf1f7.toInt()
        private const val MUTED = 0xffbec6d3.toInt()
        private const val DIM = 0xff8a94a6.toInt()
        private const val LINE = 0xff8a94a6.toInt()
        private const val AMBER = 0xffffc05b.toInt()
        private const val RED = 0xffff7e7e.toInt()
        private const val BLUE = 0xff6aa6ff.toInt()
        private const val BLUE_PRESSED = 0xff4a86df.toInt()
        private const val CONTROL = 0xff181d27.toInt()
        private const val CONTROL_LINE = 0xff5b6577.toInt()
        private const val CONTROL_PRESSED = 0xff2a3140.toInt()
    }

    private var service: LiveService? = null
    private val listener: (LiveController) -> Unit = { state -> runOnUiThread {
        showTerminalIsoOutcome(state.mode)
        syncPreview(state.mode is LiveMode.Running)
        render()
    } }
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
    // Track limits belong to this screen, not to the lifetime of its publish session.
    private var wantCamera = true
    private var micAvailable = true
    private val useMic get() = wantMic && micAvailable
    private val interruptionPreview get() = intent.getBooleanExtra(EXTRA_INTERRUPTED, false)
    private var returnOn = true
    private var ended: EndReason? = null
    private var awayNote: String? = null
    /** The screen last showed a running broadcast of another source than the one it was opened for. */
    private var showedOther = false
    /** The last broadcast's outcome ("Didn't go live · nothing was sent"): about the past, so never shown while a
     *  broadcast runs, however it was started (lead, run 51873903508: it stayed up next to "Sending"). */
    private var outcomeNote: String? = null
    private var checkedEndedIsoOutcome = false
    private var chainAnswered = false

    private lateinit var root: FrameLayout
    private lateinit var picture: FrameLayout
    private lateinit var noPicture: TextView
    private lateinit var rec: TextView
    private lateinit var isoInfo: TextView
    private lateinit var pip: android.view.TextureView
    private lateinit var pipLabel: TextView
    private lateinit var pipFrame: View
    private var pipHasFrame = false
    private var pipHasSurface = false
    private var pipDecorated = false
    private lateinit var isoOnly: TextView
    private lateinit var infoRight: TextView
    /** The first preview frame arrived (until then the panel says "Starting camera…"). */
    private var pictureSeen = false
    /** The camera before Go live, on the same preview surface; closed when live starts (PreviewCamera). */
    private val previewCamera by lazy { PreviewCamera(this) { runOnUiThread { render() } } }
    private lateinit var chip: TextView
    private lateinit var pill: TextView
    private lateinit var readinessChip: TextView
    private lateinit var banner: TextView
    /** The banner kind the person put away ([LiveScreenModel.Dismissal]). */
    private var dismissal = LiveScreenModel.Dismissal(null)
    private lateinit var micRow: TextView
    private lateinit var meter: MeterView
    private lateinit var studioChip: TextView
    private lateinit var tally: TextView
    private var previewSurface: android.view.Surface? = null
    /** The meter repaints at 10 Hz while the screen is shown (the level is a volatile read, no binder call). */
    private var lastFlow: studio.conspect.cast.tv.live.service.MediaFlow.Stopped? = null
    private val meterTick = object : Runnable {
        private var n = 0
        override fun run() {
            if (!resumed) return
            paintMeter()
            // Once a second: what each medium really sends changes without any event (a source that went quiet).
            // Re-render the screen when the flow changes; otherwise update just the live status.
            if (++n % 10 == 0) {
                val flow = (service?.rig as? studio.conspect.cast.tv.live.service.LiveRig)
                    ?.takeIf { service?.state()?.mode is LiveMode.Running }?.stopped()
                if (flow != lastFlow) { lastFlow = flow; render() }
                else if (service?.state()?.mode is LiveMode.Running) paintLiveStatus(LiveScreenModel.screen(facts(statusOnly = true)))
            }
            root.postDelayed(this, 100)
        }
    }
    private lateinit var slots: LinearLayout
    private lateinit var previewView: android.view.TextureView
    private lateinit var meterLine: LinearLayout
    /** Landscape on a phone-sized height: controls at the side (board r4-07). */
    private val side: Boolean get() = resources.configuration.orientation == android.content.res.Configuration.ORIENTATION_LANDSCAPE
    private fun sideWidthDp(): Int {
        val c = resources.configuration
        // Large text needs a wider panel for whole labels. The minimum takes priority over the 42 % width limit.
        return LiveLayout.sideWidthDp(c.screenWidthDp, c.screenHeightDp, (200 * c.fontScale.coerceAtMost(2f)).roundToInt())
    }

    /** The preview keeps the sent frame's aspect and is upright at every view size and display rotation. */
    private fun fitPreview(v: android.view.TextureView) {
        if (v.width == 0 || v.height == 0) return
        val sensor = previewSensorDeg()
        @Suppress("DEPRECATION")
        val display = when (windowManager.defaultDisplay.rotation) {
            android.view.Surface.ROTATION_90 -> 90; android.view.Surface.ROTATION_180 -> 180
            android.view.Surface.ROTATION_270 -> 270; else -> 0
        }
        // The turn the texture really applies (its transform matrix), not an assumed one: on the run's emulator the
        // landscape preview lay on its side because the texture had turned it already (lead, run 51873903508).
        val upright = studio.conspect.cast.tv.iso.camera.recordingRotation(sensor, display / 90, previewFront())
        val f = LiveLayout.previewFitFor(v.width, v.height, 1280, 720, textureDeg ?: sensor, upright, textureMirror)
        val cx = v.width / 2f; val cy = v.height / 2f
        if (f != lastFit) { lastFit = f; lastControls = null }
        val flip = LiveLayout.flipPreview(previewFront(), textureMirror)
        v.setTransform(android.graphics.Matrix().apply {
            setScale(f.sx, f.sy, cx, cy); postRotate(f.rotateDeg, cx, cy); if (flip) postScale(-1f, 1f, cx, cy)
        })
    }

    /** The clockwise turn in the preview texture's own transform, once a frame has arrived. */
    private var textureDeg: Int? = null
    private var lastFit: LiveLayout.PreviewFit? = null
    private var textureMirror = false
    private val textureMatrix = FloatArray(16)

    /** The camera the preview shows: the live rig's while live, else the screen's choice (the back camera first). */
    private fun previewCameraId(): String? = (service?.rig as? studio.conspect.cast.tv.live.service.LiveRig)?.cameraId
        ?: chosenCamera ?: studio.conspect.cast.tv.live.service.CameraChoice.initial(cameras)

    private fun previewSensorDeg(): Int = runCatching {
        val m = getSystemService(android.hardware.camera2.CameraManager::class.java)
        val id = previewCameraId() ?: return 90
        m.getCameraCharacteristics(id)[android.hardware.camera2.CameraCharacteristics.SENSOR_ORIENTATION] ?: 90
    }.getOrDefault(90)

    private fun previewFront(): Boolean = cameras.firstOrNull { it.id == previewCameraId() }?.front == true

    /** The device's cameras (read once) and the one chosen with Switch before going live. */
    private val cameras by lazy { studio.conspect.cast.tv.live.service.cameraList(getSystemService(android.hardware.camera2.CameraManager::class.java)) }
    private var chosenCamera: String? = null

    /** Switch: while live, the rig changes camera (sending and sound go on); before live, the preview does. */
    private fun switchCamera() {
        val rig = service?.rig as? studio.conspect.cast.tv.live.service.LiveRig
        if (service?.state()?.mode is LiveMode.Running && rig != null) { rig.switchCamera(); textureDeg = null; return }
        val next = studio.conspect.cast.tv.live.service.CameraChoice.next(cameras, previewCameraId()) ?: return
        chosenCamera = next
        previewCamera.cameraId = next
        previewCamera.detach(); textureDeg = null
        syncPreview()
        render()
    }

    private fun dp(v: Int) = (v * resources.displayMetrics.density).roundToInt()

    private var layoutFixture: LiveLayoutOverride? = null

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        layoutFixture = LiveLayoutOverrides.current
        if (layoutFixture != null) {
            build()
            return
        }
        val engineId = intent.getStringExtra(EXTRA_ENGINE)
        val objectId = intent.getStringExtra(EXTRA_OBJECT)
        val active = LiveService.activeIntent?.takeIf { it.engineId == engineId && it.objectId == objectId }
        val activeSource = active?.let {
            (LiveService.activeRig as? studio.conspect.cast.tv.live.service.LiveRig)?.sourceGrants?.takeIf { it.id == objectId }
        }
        val selectedSource = activeSource ?: studio.conspect.cast.tv.live.service.LiveConnection.current?.takeIf {
            it.engine.engineId == engineId && it.publish.id == objectId
        }?.publish
        wantCamera = selectedSource?.camera ?: state?.getBoolean("sourceCamera", true) ?: true
        micAvailable = selectedSource?.mic ?: state?.getBoolean("sourceMic", true) ?: true
        wantIso = state?.getBoolean("iso") ?: false
        wantMic = state?.getBoolean("mic") ?: active?.mic ?: true
        returnOn = state?.getBoolean("return") ?: true
        chosenCamera = state?.getString("cameraId")
        chosenCamera?.let { previewCamera.cameraId = it }
        build()
        // From "Sign in to keep sending": sign in now; the running broadcast resumes itself afterwards.
        if (state == null && intent.getBooleanExtra(EXTRA_SIGN_IN, false))
            startActivity(Intent(this, AccountActivity::class.java).putExtra(AccountActivity.EXTRA_RESUME, true))
        // The last broadcast's outcome, once, only if recent, and true to it: a start that never sent says what
        // failed, never "Stopped by you" (OutcomeNote). Dismissible.
        val last = OutcomeStore(LiveService.outcomeFile(this)).peek()
        if (last?.outcome == Outcome.ENDED_BATTERY && last.everSent) ended = EndReason.BATTERY
        else if (!LiveService.activeBroadcast) outcomeNote = OutcomeNote.text(last, System.currentTimeMillis())
    }

    override fun onSaveInstanceState(out: Bundle) {
        super.onSaveInstanceState(out)
        out.putBoolean("iso", wantIso); out.putBoolean("mic", wantMic); out.putBoolean("return", returnOn)
        out.putBoolean("sourceCamera", wantCamera)
        out.putBoolean("sourceMic", micAvailable)
        out.putString("cameraId", chosenCamera)
    }

    override fun onStart() {
        super.onStart()
        if (layoutFixture != null) return
        bindService(Intent(this, LiveService::class.java), conn, 0)
    }

    // The service can own the camera even before binding completes or while its camera is temporarily closed.
    private fun syncPreview(running: Boolean = service?.state()?.mode is LiveMode.Running) {
        // The interruption route has no trustworthy track selection until the studio is reconnected.
        if (interruptionPreview || !wantCamera || running || LiveService.activeBroadcast) previewCamera.detach()
        else if (resumed && previewSurface != null) previewCamera.attach()
    }

    private val serviceCameraReleased: () -> Unit = { runOnUiThread { syncPreview() } }

    override fun onResume() {
        super.onResume()
        if (layoutFixture != null) { render(); return }
        resumed = true
        studio.conspect.cast.tv.live.service.LivePreview.listenForCameraRelease(serviceCameraReleased)
        service?.screenVisible(true)
        service?.takeAwayNoteMs()?.let { awayNote = "Not sending for ${it / 60_000} min while you were away" }
        syncPreview()
        render()
        root.post(meterTick)
        if (backFromSettings) { backFromSettings = false; readiness() }
    }

    override fun onPause() {
        shownCells.values.forEach { (it.control as? HoldButton)?.cancelHold() }
        stopConfirmation?.dismiss()
        stopConfirmation = null
        if (layoutFixture != null) { super.onPause(); return }
        resumed = false
        studio.conspect.cast.tv.live.service.LivePreview.unlistenForCameraRelease(serviceCameraReleased)
        root.removeCallbacks(meterTick)
        val live = service?.state()?.mode is LiveMode.Running
        service?.screenVisible(false)
        previewCamera.detach() // never hold the camera while not shown
        // The first leave while live says once that the broadcast keeps going.
        if (live && ReadinessProbe.takeShownOnce(this, "first_leave")) shownOnce()
        super.onPause()
    }

    override fun onStop() {
        if (layoutFixture != null) { super.onStop(); return }
        service?.unobserve(listener)
        runCatching { unbindService(conn) }
        service = null
        super.onStop()
    }

    // ---- view building -------------------------------------------------------------------------------------------

    private fun outline(fill: Int, stroke: Int, radius: Int, strokeDp: Int = 2) = GradientDrawable().apply {
        setColor(fill); cornerRadius = dp(radius).toFloat(); if (strokeDp > 0) setStroke(dp(strokeDp), stroke)
    }

    private fun label(size: Float, color: Int = WHITE, bold: Boolean = false) = TextView(this).apply {
        setTextSize(TypedValue.COMPLEX_UNIT_SP, size); setTextColor(color)
        if (bold) setTypeface(Typeface.DEFAULT, Typeface.BOLD)
    }

    /** A drawn vector icon (res/drawable), tinted; never a font glyph or emoji. */
    private fun icon(res: Int, sizeDp: Int, tint: Int = WHITE): android.graphics.drawable.Drawable =
        checkNotNull(getDrawable(res)).mutate().apply { setTint(tint); setBounds(0, 0, dp(sizeDp), dp(sizeDp)) }

    private fun res(i: Icon) = when (i) {
        Icon.MINUS_CIRCLE -> R.drawable.ic_minus_circle; Icon.SPINNER -> R.drawable.ic_spinner
        Icon.ARROW_UP -> R.drawable.ic_arrow_up; Icon.WARNING -> R.drawable.ic_warning; Icon.HELP -> R.drawable.ic_help_circle
        Icon.MIC -> R.drawable.ic_mic; Icon.MIC_OFF -> R.drawable.ic_mic_off; Icon.HEADPHONES -> R.drawable.ic_headphones
        Icon.SWITCH -> R.drawable.ic_switch_camera; Icon.RECORD -> R.drawable.ic_record; Icon.STOP -> R.drawable.ic_stop_live
        Icon.CHECK -> R.drawable.ic_check; Icon.SIGNAL -> R.drawable.ic_signal; Icon.CAMERA_OFF -> R.drawable.ic_camera_off
        Icon.REC_DOT -> R.drawable.ic_rec_dot
    }

    /** Status, not a control: text with a leading icon, never clickable or focusable. */
    private fun status(size: Float, bold: Boolean = true) = label(size, bold = bold).apply {
        gravity = Gravity.CENTER_VERTICAL; compoundDrawablePadding = dp(8)
        isClickable = false; isFocusable = false
    }

    private fun build() {
        root = FrameLayout(this).apply { setBackgroundColor(BG); fitsSystemWindows = true }
        val column = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        root.addView(column, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))

        // The picture panel: the camera's own second target (LivePreview), exactly what is sent; the preview camera
        // runs before Go live too (PreviewCamera). No picture: the board's camera-off icon and the reason.
        picture = FrameLayout(this).apply { setBackgroundColor(PANEL) }
        column.addView(picture, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
        val preview = android.view.TextureView(this).apply {
            contentDescription = "Camera preview"
            // Aspect kept at every size and rotation, upright, with bars (lead, run 51862616491: square in portrait,
            // 7:1 in landscape): the stretch is undone and the display's turn taken back (LiveLayout.previewFit).
            if (layoutFixture == null) addOnLayoutChangeListener { v, _, _, _, _, _, _, _, _ -> fitPreview(v as android.view.TextureView) }
            if (layoutFixture == null) surfaceTextureListener = object : android.view.TextureView.SurfaceTextureListener {
                override fun onSurfaceTextureAvailable(t: android.graphics.SurfaceTexture, w: Int, h: Int) {
                    t.setDefaultBufferSize(1280, 720)
                    previewSurface = android.view.Surface(t)
                    studio.conspect.cast.tv.live.service.LivePreview.set(previewSurface)
                    syncPreview()
                }
                override fun onSurfaceTextureSizeChanged(t: android.graphics.SurfaceTexture, w: Int, h: Int) { fitPreview(previewView) }
                override fun onSurfaceTextureDestroyed(t: android.graphics.SurfaceTexture): Boolean {
                    previewCamera.detach()
                    // Detach from the camera first; the texture is released by the view after this returns.
                    if (studio.conspect.cast.tv.live.service.LivePreview.surface === previewSurface)
                        studio.conspect.cast.tv.live.service.LivePreview.set(null)
                    previewSurface?.release(); previewSurface = null
                    return true
                }
                override fun onSurfaceTextureUpdated(t: android.graphics.SurfaceTexture) {
                    t.getTransformMatrix(textureMatrix)
                    val turn = LiveLayout.textureTurn(textureMatrix)
                    val mirror = LiveLayout.textureMirrored(textureMatrix)
                    if (turn != textureDeg || mirror != textureMirror) {
                        textureDeg = turn; textureMirror = mirror
                        if (studio.conspect.cast.tv.BuildConfig.DEBUG) android.util.Log.i("LiveScreen", "texture turn=$turn mirrored=$mirror sensor=${previewSensorDeg()} front=${previewFront()}")
                        fitPreview(previewView)
                    }
                    if (!pictureSeen) { pictureSeen = true; runOnUiThread { render() } }
                }
            }
        }
        previewView = preview
        picture.addView(preview, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        noPicture = status(17f, bold = false).apply {
            gravity = Gravity.CENTER; setTextColor(MUTED); compoundDrawablePadding = dp(12)
            setCompoundDrawablesRelative(null, icon(R.drawable.ic_camera_off, 56, MUTED), null, null)
        }
        val top = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(16), dp(12), dp(16), 0) }
        val largeText = resources.configuration.fontScale >= LiveScreenModel.FOLD_SCALE
        val stack = largeText && !side
        if (!stack) {
            picture.addView(noPicture, FrameLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT, Gravity.CENTER))
            picture.addView(top, FrameLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT, Gravity.TOP))
        }
        // Board r4-05: studio name left, tally right, above the state chip.
        val bar = LinearLayout(this).apply {
            orientation = if (stack) LinearLayout.VERTICAL else LinearLayout.HORIZONTAL
            gravity = if (stack) Gravity.START else Gravity.CENTER_VERTICAL
        }
        studioChip = status(15f).apply {
            background = outline(SCRIM, SCRIM, 20, 0); setPadding(dp(14), dp(8), dp(14), dp(8))
            text = intent.getStringExtra(EXTRA_DESTINATION) ?: "Studio"
        }
        tally = status(15f, bold = false).apply {
            background = outline(SCRIM, LINE, 20); setPadding(dp(12), dp(8), dp(14), dp(8))
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        bar.addView(studioChip, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
        if (!stack) bar.addView(View(this), LinearLayout.LayoutParams(0, 1, 1f))
        bar.addView(tally, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply { if (stack) topMargin = dp(4) })
        top.addView(bar, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { bottomMargin = dp(10) })
        val chipRow = LinearLayout(this).apply {
            orientation = if (stack) LinearLayout.VERTICAL else LinearLayout.HORIZONTAL; gravity = Gravity.CENTER
            minimumHeight = dp(48); setPadding(dp(16), dp(6), dp(16), dp(6))
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        chip = status(17f)
        pill = status(15f).apply {
            setTextColor(BG); background = outline(AMBER, AMBER, 20); setPadding(dp(10), dp(4), dp(10), dp(4))
        }
        chipRow.addView(chip, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
        chipRow.addView(pill, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply {
            if (stack) topMargin = dp(4) else marginStart = dp(10)
        })
        top.addView(chipRow, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        rec = status(16f).apply {
            background = outline(SCRIM, SCRIM, 20, 0); setPadding(dp(12), dp(6), dp(14), dp(6))
            setCompoundDrawablesRelative(icon(R.drawable.ic_rec_dot, 18), null, null, null)
        }
        top.addView(rec, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply { topMargin = dp(10) })
        // The one tappable thing up here: reads as a link (underlined text, chevron), opens the list in one tap.
        readinessChip = label(15f, AMBER, true).apply {
            // Its own scrim: amber straight on a bright picture is unreadable (lead, run 51862616491).
            background = outline(0xe60a0c10.toInt(), 0xe60a0c10.toInt(), 14, 0)
            setPadding(dp(12), dp(8), dp(12), dp(8)); minHeight = dp(48); gravity = Gravity.CENTER_VERTICAL
            compoundDrawablePadding = dp(8); paintFlags = paintFlags or android.graphics.Paint.UNDERLINE_TEXT_FLAG
            setOnClickListener { readiness() }
        }
        top.addView(readinessChip, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply { topMargin = dp(6) })

        // The return picture-in-picture (board r4-04/05). Publish its surface independently of the return leg.
        pip = android.view.TextureView(this).apply {
            contentDescription = "Return picture"
            isOpaque = false
            // No background here: TextureView throws on any non-null background (targetSdk >= 24), which crashed
            // this screen on open (run 51856589238). pipBox draws the outline.
            if (layoutFixture == null) surfaceTextureListener = object : android.view.TextureView.SurfaceTextureListener {
                private val slot = studio.conspect.cast.tv.live.service.ReturnPreview.slot
                private val leases = java.util.IdentityHashMap<android.graphics.SurfaceTexture,
                    studio.conspect.cast.tv.live.media.ReturnSurfaceLease<android.view.Surface>>()
                private var texture: android.graphics.SurfaceTexture? = null

                override fun onSurfaceTextureAvailable(t: android.graphics.SurfaceTexture, w: Int, h: Int) {
                    if (leases.containsKey(t)) return
                    val surface = android.view.Surface(t)
                    val lease = studio.conspect.cast.tv.live.media.ReturnSurfaceLease(surface) {
                        try { surface.release() } finally { t.release() }
                    }
                    leases[t] = lease
                    texture = t
                    pipHasSurface = true
                    pipHasFrame = false
                    paintReturnPreview()
                    slot.publish(lease)
                }
                override fun onSurfaceTextureSizeChanged(t: android.graphics.SurfaceTexture, w: Int, h: Int) {}
                override fun onSurfaceTextureDestroyed(t: android.graphics.SurfaceTexture): Boolean {
                    val lease = leases.remove(t) ?: return true
                    slot.withdraw(lease)
                    lease.retire()
                    if (texture === t) {
                        texture = null
                        pipHasSurface = false
                        pipHasFrame = false
                        paintReturnPreview()
                    }
                    // The lease, not TextureView, releases the texture after the decoder gives its ticket back.
                    return false
                }
                override fun onSurfaceTextureUpdated(t: android.graphics.SurfaceTexture) {
                    if (texture === t && !pipHasFrame) { pipHasFrame = true; paintReturnPreview() }
                }
            }
        }
        pipLabel = label(13f, WHITE, true).apply {
            text = "Return"; visibility = View.INVISIBLE; setPadding(dp(8), dp(4), dp(8), dp(4))
        }
        val pipBox = FrameLayout(this)
        pipBox.addView(pip, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        pipBox.addView(pipLabel, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT, Gravity.TOP or Gravity.END))
        picture.addView(pipBox, FrameLayout.LayoutParams(dp(168), dp(96), Gravity.BOTTOM or Gravity.END)
            .apply { setMargins(0, 0, dp(16), dp(128)) })
        pipFrame = pipBox

        // ISO format and time left (board r4-04), above the bottom edge of the picture.
        isoInfo = label(14f).apply {
            background = outline(SCRIM, SCRIM, 14, 0); setPadding(dp(12), dp(8), dp(12), dp(8))
        }
        val notes = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        notes.addView(isoInfo, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply { bottomMargin = dp(4) })
        banner = label(15f, bold = true).apply {
            background = outline(0xe60a0c10.toInt(), AMBER, 14)
            setPadding(dp(14), dp(10), dp(14), dp(10)); gravity = Gravity.CENTER; compoundDrawablePadding = dp(8)
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        notes.addView(banner, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        if (stack) {
            val overlay = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
            overlay.addView(top, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
            val messageArea = FrameLayout(this)
            messageArea.addView(noPicture, FrameLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT, Gravity.CENTER))
            overlay.addView(messageArea, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
            overlay.addView(notes, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT)
                .apply { setMargins(dp(16), 0, dp(16), dp(12)) })
            picture.addView(overlay, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        } else picture.addView(notes, FrameLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT, Gravity.BOTTOM)
            .apply { setMargins(dp(16), 0, dp(16), dp(12)) })

        val bottom = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL; setBackgroundColor(BG)
            setPadding(dp(12), dp(8), dp(12), dp(16)) // 16 dp clearance above the gesture area
        }
        column.addView(bottom, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        // Info row (board r4-04/05): mic icon, name and meter on the left; readiness or link quality on the right.
        val micLine = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL; minimumHeight = dp(44) }
        micRow = status(15f, bold = false)
        meter = MeterView(this, studio.conspect.cast.tv.live.service.MicLevel.STEPS)
        isoOnly = status(13f).apply { setTextColor(AMBER); background = outline(0, AMBER, 10); setPadding(dp(8), dp(2), dp(8), dp(2)); text = "ISO only" }
        // Wraps onto more lines rather than being cut (lead, run 51873903508: "Round trip 20 m" at font 2.0 and
        // "Mic only: camera perm…" at normal size): it takes the row's slack and never more than the row.
        infoRight = status(15f, bold = false).apply { gravity = Gravity.END or Gravity.CENTER_VERTICAL; ellipsize = null; setSingleLine(false) }
        micLine.addView(micRow, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
        micLine.addView(meter, LinearLayout.LayoutParams(dp(96), dp(22)).apply { marginStart = dp(12) })
        micLine.addView(isoOnly, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply { marginStart = dp(8) })
        // The check (or signal) stays beside its words: the right text takes the slack and wraps inside it.
        micLine.addView(infoRight, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f).apply { marginStart = dp(12) })
        bottom.addView(micLine, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        // Font scale >= 1.75: the meter leaves the row and gets its own line (never dropped; lead, font-2 shot).
        meterLine = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
        bottom.addView(meterLine, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { topMargin = dp(4) })
        slots = LinearLayout(this).apply {
            orientation = if (side) LinearLayout.VERTICAL else LinearLayout.HORIZONTAL
            // Every control's box starts at the same line (lead: button tops varied with their label's height).
            gravity = if (side) Gravity.CENTER else Gravity.TOP or Gravity.CENTER_HORIZONTAL
            isBaselineAligned = false
        }
        if (side) {
            // Board r4-07 (landscape): the picture keeps the height, the controls stand at the side. Lead, run
            // 51904479070: in a 176 dp panel the round-trip text got no width, wrapped a letter per line and took the
            // panel's height, and the five controls were drawn over each other at the bottom. Here the info row
            // stacks (mic and meter, then the right-hand text), and the controls get the rest (sidePlan).
            column.orientation = LinearLayout.HORIZONTAL
            (picture.layoutParams as LinearLayout.LayoutParams).apply { width = 0; height = MATCH_PARENT; weight = 1f }
            bottom.layoutParams = LinearLayout.LayoutParams(dp(sideWidthDp()), MATCH_PARENT)
            bottom.setPadding(dp(8), dp(8), dp(8), dp(8))
            micLine.removeView(infoRight)
            // A 200 dp side panel cannot fit the mic, meter and ISO-only badge together.
            // Keep the badge independent of the meter row, which disappears at normal scale.
            micLine.removeView(isoOnly)
            // Keep the enlarged mic label and its meter adjacent, before either status message.
            bottom.addView(isoOnly, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
            (meter.layoutParams as LinearLayout.LayoutParams).width = dp(64)
            infoRight.gravity = Gravity.START or Gravity.CENTER_VERTICAL
            bottom.addView(infoRight, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
            bottom.addView(slots, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f).apply { topMargin = dp(8) })
            slots.addOnLayoutChangeListener { _, _, t, _, b, _, ot, _, ob -> if (b - t != ob - ot) root.post { render() } }
        } else {
            if (largeText) {
                micLine.removeView(infoRight)
                infoRight.gravity = Gravity.START or Gravity.CENTER_VERTICAL
                bottom.addView(infoRight, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
            }
            bottom.addView(slots, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { topMargin = dp(8) })
        }
        setContentView(root)
    }

    // ---- state ---------------------------------------------------------------------------------------------------

    private var micLabel = "Phone mic"

    /** Mic name with its drawn icon and the 8-bar meter; dimmed when not sent for live, as on the board. */
    private fun paintMeter() {
        if (!::micRow.isInitialized) return
        val lvl = (service?.rig as? studio.conspect.cast.tv.live.service.LiveRig)?.micLevel ?: 0
        val n = studio.conspect.cast.tv.live.service.MicLevel.STEPS
        // setText and a new description 10 times a second each fired an accessibility content change, so TalkBack
        // would re-announce the level without end. The text changes only with the label; the spoken level moves in
        // coarse steps. (The empty uiautomator dumps of runs 775f24d0/72c500b8 were the harness's /dev/tty, not this:
        // no run ever logged "could not get idle state".)
        if (micRow.text?.toString() != micLabel) micRow.text = micLabel
        meter.level = lvl
        val said = "$micLabel, level ${MicLevelWords.coarse(lvl, n)}"
        if (micRow.contentDescription?.toString() != said) micRow.contentDescription = said
    }

    private var readinessRows: List<CheckRow> = emptyList()

    /** Read once on the terminal service transition, not from render or the meter timer. */
    private fun showTerminalIsoOutcome(mode: LiveMode) {
        if (mode is LiveMode.Running) checkedEndedIsoOutcome = false
        if (checkedEndedIsoOutcome || mode != LiveMode.Ended(Outcome.ISO_FAILED)) return
        val record = OutcomeStore(LiveService.outcomeFile(this)).peek() ?: return
        if (record.outcome != Outcome.ISO_FAILED) return
        checkedEndedIsoOutcome = true
        outcomeNote = OutcomeNote.text(record, System.currentTimeMillis())
    }

    private fun facts(statusOnly: Boolean = false): ScreenFacts {
        val c = service?.state()
        val r = c?.mode as? LiveMode.Running
        val phase = when {
            r == null || !r.live -> LivePhase.IDLE
            service?.rig?.sending == true -> LivePhase.SENDING
            service?.everSent == true -> LivePhase.NOT_SENDING
            else -> LivePhase.CONNECTING
        }
        if (!statusOnly) readinessRows = Readiness.rows(ReadinessProbe.facts(this, wantCamera = wantCamera, wantMic = useMic, wantIso = wantIso))
        val rig = service?.rig as? studio.conspect.cast.tv.live.service.LiveRig
        val flow = if (phase == LivePhase.SENDING) rig?.stopped() else null
        // Capture problems drive preview controls. Missing delivery drives only the live status.
        val problem = when {
            !(r?.intent?.camera ?: wantCamera) -> null
            checkSelfPermission(Manifest.permission.CAMERA) != android.content.pm.PackageManager.PERMISSION_GRANTED -> "Camera permission off"
            r != null -> rig?.failure?.takeIf { it.startsWith("Camera") }
            else -> previewCamera.problem
        }
        return ScreenFacts(phase, camera = r?.intent?.camera ?: wantCamera, micWanted = r?.intent?.mic ?: useMic,
            micAvailable = r?.intent?.mic ?: micAvailable,
            // REC only while the rig's file is really being written (a take that could not start shows no timer).
            muted = c?.muted == true, inCall = c?.inCall == true, iso = r?.iso == true && rig?.isoRecording == true,
            isoWanted = r?.iso == true,
            recordIsoOnStart = r == null && wantIso,
            returnOn = r?.intent?.returnOn ?: returnOn, readiness = readinessRows, ended = if (r == null) ended else null,
            fontScale = resources.configuration.fontScale, cameraProblem = problem, rttMs = rig?.rttMs,
            sinceMs = r?.sinceMs, nowMs = android.os.SystemClock.elapsedRealtime(), tally = rig?.tally ?: "unknown",
            cameraStopped = flow?.camera, micStopped = flow?.mic, returnAvailable = if (r != null) rig?.returnAvailable else null,
            overloaded = r != null && service?.encoderOverloaded == true,
            batteryWarning = if (r != null) service?.batteryWarning else null,
            personHold = if (r != null) rig?.personHold else null,
            signInNeeded = r?.live == true && rig?.let {
                it.sessionLost && studio.conspect.cast.tv.live.session.Notice.SignInNeeded in it.notices
            } == true,
            otherDevice = r != null && rig?.otherDevice == true, cameraCount = cameras.size,
            switching = r != null && rig?.switching == true, switchNotice = if (r != null) rig?.switchNotice else null,
            lowLight = if (r != null) rig?.lowLight else null,
            refusal = if (r != null) rig?.notices?.filterIsInstance<studio.conspect.cast.tv.live.session.Notice.Refused>()
                ?.firstOrNull()?.let(studio.conspect.cast.tv.live.session.RefusalWords::line) else null,
            isoProblem = if (r != null) rig?.isoProblem else null,
            interruptionPreview = r == null && interruptionPreview)
    }

    private var paintedTally: Chip? = null
    private var paintedInfo: InfoRow? = null
    private fun paintLiveStatus(s: Screen) {
        s.tally?.takeIf { it != paintedTally }?.let { t ->
            paintedTally = t
            tally.text = t.text
            val ink = if (t.style == ChipStyle.FILLED) BG else WHITE
            tally.setTextColor(ink)
            tally.background = if (t.style == ChipStyle.FILLED) outline(RED, RED, 20) else outline(SCRIM, LINE, 20)
            tally.setCompoundDrawablesRelative(t.icon?.let { icon(res(it), 20, ink) }, null, null, null)
        }
        rec.visibility = if (s.rec != null) View.VISIBLE else View.GONE
        if (rec.text.toString() != s.rec.orEmpty()) rec.text = s.rec
        s.info?.takeIf { it != paintedInfo }?.let { info ->
            paintedInfo = info
            infoRight.text = info.right
            infoRight.setTextColor(if (info.rightWarn) AMBER else WHITE)
            infoRight.setCompoundDrawablesRelative(info.rightIcon?.let { icon(res(it), 20, if (info.rightWarn) AMBER else WHITE) }, null, null, null)
        }
    }

    private fun paintReturnPreview() {
        if (!::pipFrame.isInitialized) return
        val rig = service?.rig as? studio.conspect.cast.tv.live.service.LiveRig
        val playing = rig?.returnPlaying == true
        if (!playing && pipDecorated) pipHasFrame = false
        val show = playing && pipHasFrame
        // Keep the texture drawable for the first buffer. Never reveal a previous session's pixels.
        pip.alpha = if (show || !pipHasSurface) 1f else 0f
        pip.importantForAccessibility = if (show) View.IMPORTANT_FOR_ACCESSIBILITY_AUTO else View.IMPORTANT_FOR_ACCESSIBILITY_NO
        if (show == pipDecorated) return
        pipDecorated = show
        pipLabel.visibility = if (show) View.VISIBLE else View.INVISIBLE
        pipFrame.background = if (show) outline(0xff000000.toInt(), WHITE, 8) else null
    }

    /**
     * The running broadcast when it is not the source this screen was opened for (Back, then a connection to another
     * studio). The service's state and controls are that broadcast's, so the screen must carry its name.
     */
    private fun otherBroadcast(): LiveIntent? = otherLiveBroadcast(
        if (layoutFixture == null) LiveService.activeIntent else layoutFixture?.active,
        intent.getStringExtra(EXTRA_ENGINE), intent.getStringExtra(EXTRA_OBJECT),
    )

    private fun paintStudio() {
        val other = otherBroadcast()
        // The away note was about the other broadcast: it must not stay once the name changes back.
        if (showedOther && other == null) awayNote = null
        showedOther = other != null
        studioChip.text = liveStudioLabel(other, intent.getStringExtra(EXTRA_DESTINATION))
    }

    private fun render() {
        if (!::slots.isInitialized) return
        paintStudio()
        val fixture = layoutFixture
        val f = fixture?.facts ?: facts()
        val s = LiveScreenModel.screen(f)
        chip.text = s.chip.text
        val chipRow = chip.parent as View
        chipRow.background = when (s.chip.style) {
            ChipStyle.FILLED -> outline(WHITE, WHITE, 24)
            ChipStyle.OUTLINED -> outline(SCRIM, WHITE, 24)
            ChipStyle.WARNING -> outline(SCRIM, RED, 24)
        }
        val chipInk = if (s.chip.style == ChipStyle.FILLED) BG else WHITE
        chip.setTextColor(chipInk)
        chip.setCompoundDrawablesRelative(s.chip.icon?.let { icon(res(it), 22, chipInk) }, null, null, null)
        pill.visibility = if (s.chip.pill != null) View.VISIBLE else View.GONE
        pill.text = s.chip.pill
        pill.setCompoundDrawablesRelative(if (s.chip.pill != null) icon(R.drawable.ic_mic_off, 18, BG) else null, null, null, null)
        paintLiveStatus(s)
        readinessChip.visibility = if (s.readinessTitle != null) View.VISIBLE else View.GONE
        readinessChip.text = s.readinessTitle
        readinessChip.contentDescription = s.readinessTitle?.let { "$it. Open the list" }
        readinessChip.setCompoundDrawablesRelative(icon(R.drawable.ic_warning, 20, AMBER), null, icon(R.drawable.ic_chevron, 18, AMBER), null)
        // No picture: never an empty panel without the reason. Before the first frame: "Starting camera…".
        val why = s.noPicture ?: if (fixture == null && !pictureSeen) "Starting camera…" else null
        noPicture.visibility = if (why != null) View.VISIBLE else View.GONE
        noPicture.text = why
        // ISO: format and time left while choosing or recording (board r4-04).
        val isoShown = f.isoWanted || f.recordIsoOnStart
        isoInfo.visibility = if (isoShown && s.noPicture == null) View.VISIBLE else View.GONE
        if (isoShown) isoInfo.text = isoLine(f.micWanted, fixture != null)
        // The sign-in chain ends 30 days after sign-in (server rule): said in the last days, never a stop.
        // A broadcast that runs makes the last one's outcome history: dropped at once, and from the store.
        if (fixture == null && f.phase != LivePhase.IDLE && outcomeNote != null) {
            outcomeNote = null
            OutcomeStore(LiveService.outcomeFile(this)).clear()
        }
        val past = if (fixture == null) LiveScreenModel.pastNote(awayNote, outcomeNote, f.phase) else null
        val candidate = s.banner ?: past ?: if (fixture == null) studio.conspect.cast.tv.live.service.LiveConnection.chain()?.text else null
        // Lead (run 51983225529, on 902ba909): the banner lies over the bottom of the picture, so every note can be
        // put away with its cross, keyed on its kind (Screen.bannerKey): it shows again when that state ends and
        // starts again, a battery band is crossed, or a refusal names another part.
        val candidateKey = if (candidate == s.banner) s.bannerKey else candidate
        dismissal = dismissal.next(candidateKey)
        val note = candidate?.takeIf { !dismissal.hides(candidateKey) }
        banner.visibility = if (note != null) View.VISIBLE else View.GONE
        val pastNote = s.banner == null && past != null && note == past
        val dismissible = note != null
        banner.text = note
        banner.setCompoundDrawablesRelative(null, null, if (dismissible) icon(R.drawable.ic_close, 20) else null, null)
        banner.setOnClickListener(if (dismissible) View.OnClickListener {
            // The last broadcast's note is news: dismissed for good. A state note: hidden while its words stay.
            if (pastNote) { awayNote = null; outcomeNote = null; ended = null; OutcomeStore(LiveService.outcomeFile(this)).clear() }
            else dismissal = LiveScreenModel.Dismissal(candidateKey)
            render()
        } else null)
        banner.isClickable = dismissible
        banner.contentDescription = if (dismissible) "$note. Dismiss" else null
        // Info row.
        val info = s.info
        micLabel = s.micLabel.takeIf { it != "ISO only" } ?: "Phone mic"
        if (info != null) {
            val micInk = if (info.micIcon == Icon.MIC_OFF && f.muted) AMBER else WHITE
            micRow.setCompoundDrawablesRelative(icon(res(info.micIcon), 22, micInk), null, null, null)
            meter.dim = info.meterDim
            // Never dropped: in the row at normal sizes, on its own line at large font scales.
            val host = if (s.meterInRow) micRow.parent as LinearLayout else meterLine
            if (meter.parent !== host) {
                (meter.parent as? LinearLayout)?.removeView(meter)
                if (host === meterLine) host.addView(meter, LinearLayout.LayoutParams(dp(160), dp(22)).apply { marginStart = dp(34) })
                else host.addView(meter, 1, LinearLayout.LayoutParams(dp(96), dp(22)).apply { marginStart = dp(12) })
            }
            meter.visibility = View.VISIBLE
            meterLine.visibility = if (s.meterInRow) View.GONE else View.VISIBLE
            isoOnly.visibility = if (info.isoOnly) View.VISIBLE else View.GONE
        }
        paintReturnPreview()
        paintMeter()
        renderControls(s.buttons)
        if (fixture == null) {
            if (::previewView.isInitialized) fitPreview(previewView)
            stateLine(s, why, note)
            if (studio.conspect.cast.tv.BuildConfig.DEBUG) slots.post { controlsLine() }
        }
    }

    private data class BroadcastTarget(val service: LiveService, val engine: String, val source: String,
        val sinceMs: Long, val startedAtMs: Long)

    private fun broadcastTarget(): BroadcastTarget? {
        val bound = service ?: return null
        val running = bound.state().mode as? LiveMode.Running ?: return null
        return BroadcastTarget(bound, running.intent.engineId, running.intent.objectId,
            running.sinceMs, running.intent.startedAtMs)
    }

    private data class Controls(val buttons: List<studio.conspect.cast.tv.live.ui.Button>, val target: BroadcastTarget?,
        val side: Boolean, val widthDp: Int, val heightDp: Int, val density: Float, val fontScale: Float)

    private var renderedControls: Controls? = null
    private var stopConfirmation: AlertDialog? = null

    private fun renderControls(buttons: List<studio.conspect.cast.tv.live.ui.Button>) {
        val density = resources.displayMetrics.density
        val widthDp = if (side) sideWidthDp() - 16
            else ((resources.displayMetrics.widthPixels / density - 24) / buttons.size).toInt()
        val heightDp = if (!side) 0 else if (slots.height > 0) (slots.height / density).toInt()
            else resources.configuration.screenHeightDp - 140
        var controls = Controls(buttons, broadcastTarget(), side, widthDp, heightDp, density, resources.configuration.fontScale)
        // A status-only update must not detach the control midway through a hold.
        val previous = renderedControls
        if (previous == controls) return
        // A status line can wrap or disappear in landscape. Keep the old row plan only while an
        // unchanged Stop is pressed. Refresh sibling cells now and recompute from current facts on release.
        if (side && previous != null && previous.heightDp != heightDp && previous.buttons.size == buttons.size &&
            previous.copy(buttons = buttons, heightDp = heightDp) == controls) {
            val pressed = shownCells.mapNotNull { (i, cell) ->
                (cell.control as? HoldButton)?.takeIf { it.holding && previous.buttons[i] == buttons[i] }
            }
            if (pressed.isNotEmpty()) {
                for (button in pressed) button.afterHold = {
                    root.post { if (resumed && !isDestroyed && !isFinishing) render() }
                }
                controls = controls.copy(heightDp = previous.heightDp)
                if (previous == controls) return
            }
        }
        if (previous?.target != controls.target) {
            stopConfirmation?.dismiss()
            stopConfirmation = null
        }
        renderedControls = controls
        // A sibling can change (e.g. Mic stopped) while Stop owns a touch or key. Replace only
        // changed cells in the existing rows; even a brief detach cancels the hold.
        val reuseRows = previous != null && previous.buttons.size == buttons.size && previous.copy(buttons = buttons) == controls
        if (!reuseRows) {
            slots.removeAllViews()
            shownCells.clear()
        }
        fun put(parent: LinearLayout, i: Int, params: LinearLayout.LayoutParams, make: () -> View) {
            if (reuseRows) {
                if (previous?.buttons?.get(i) == buttons[i]) return
                val position = parent.indexOfChild(shownCells.getValue(i).cell)
                parent.removeViewAt(position)
                parent.addView(make(), position, params)
            } else parent.addView(make(), params)
        }
        if (side) {
            // One label line at the person's font (13 sp label): its real line height from the paint, in dp.
            val lineDp = run {
                val p = android.graphics.Paint().apply { textSize = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, 13f, resources.displayMetrics); isFakeBoldText = true }
                kotlin.math.ceil(p.fontMetrics.let { it.descent - it.ascent } / density).toInt()
            }
            val plan = LiveLayout.sidePlan(controls.heightDp, widthDp, buttons.size, labelLineDp = lineDp)
            // More than one column: the label goes under its box on ONE line (a beside label would get ~20 dp). Run
            // 775f24d0, font 2.0: two-line labels under 48 dp boxes were cut in half, Stop's included. The plan keeps
            // the label's line height in each row; if less is left, the label's text shrinks to fit it.
            val two = plan.cols > 1
            val labelHpx = if (two) dp(plan.labelHdp).toFloat() else Float.MAX_VALUE
            val sizes = LiveLayout.SlotSizes(plan.boxDp, plan.boxDp)
            for ((index, row) in LiveLayout.sideRows(buttons.size, plan.cols).withIndex()) {
                val line = if (reuseRows) slots.getChildAt(index) as LinearLayout else
                    LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
                for (i in row) put(line, i, LinearLayout.LayoutParams(0, MATCH_PARENT, 1f)) {
                    slot(controls, i, sizes, plan.cellWdp, beside = !two,
                        labelLines = if (two) 2 else 3, labelHpx = labelHpx)
                }
                if (reuseRows) continue
                if (row.size < plan.cols) line.addView(View(this), LinearLayout.LayoutParams(0, 1, (plan.cols - row.size).toFloat()))
                slots.addView(line, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
            }
        } else {
            val sizes = LiveLayout.slotSizes(widthDp, side)
            for (i in buttons.indices) put(slots, i, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f)) {
                slot(controls, i, sizes, widthDp)
            }
        }
    }

    // Landscape can lay out indices 0, 2, 1 in that order. Key by model index, not insertion order.
    private data class ShownCell(val cell: View, val label: String, val control: View, val caption: TextView)
    private val shownCells = mutableMapOf<Int, ShownCell>()
    private var lastControls: String? = null

    /**
     * Debug builds: each control's box on screen (px) and whether its label is cut off, for the CI layout check (the
     * app knows its own layout, including whether a label is cut off, which a UI dump cannot say). No ids, tokens or URLs.
     */
    private fun controlsLine() {
        val at = IntArray(2)
        root.getLocationOnScreen(at)
        // pid and the display's real size: the harness rejects a line from another process or another rotation (lead:
        // the app logs only on change, so the last line in logcat could be an old screen's).
        val real = android.graphics.Point()
        @Suppress("DEPRECATION") windowManager.defaultDisplay.getRealSize(real)
        val parts = mutableListOf("pid=${android.os.Process.myPid()}", "disp=${real.x}x${real.y}",
            "win=[${at[0]},${at[1]}][${at[0] + root.width},${at[1] + root.height}]")
        // The shown picture's box on screen (lead: the probe compares it with the receiver's picture, all 8 turns).
        if (::previewView.isInitialized && previewView.width > 0) {
            val p = IntArray(2); previewView.getLocationOnScreen(p)
            val f = lastFit
            if (f != null) {
                val cx = p[0] + previewView.width / 2f; val cy = p[1] + previewView.height / 2f
                parts += "picture=[${(cx - f.shownW / 2).toInt()},${(cy - f.shownH / 2).toInt()}][${(cx + f.shownW / 2).toInt()},${(cy + f.shownH / 2).toInt()}]" +
                    ",front=${previewFront()}"
            }
        }
        for ((_, label, v, tv) in shownCells.values) {
            if (!v.isAttachedToWindow || v.width == 0) { parts += "$label=none"; continue }
            v.getLocationOnScreen(at)
            // Cut off: the text needs more height than its view has, is ellipsized, or the view runs past its cell.
            val lay = tv.layout
            val clipped = lay != null && (lay.height + tv.paddingTop + tv.paddingBottom > tv.height + 1 ||
                (0 until lay.lineCount).any { lay.getEllipsisCount(it) > 0 } ||
                tv.bottom > ((tv.parent as? View)?.height ?: Int.MAX_VALUE) + 1)
            // The label's effective size in dp, and whether its short form is shown (lead: a floor, checked in CI).
            val sizeDp = "%.1f".format(java.util.Locale.ROOT, tv.textSize / resources.displayMetrics.density)
            val short = tv.text.toString() != label
            parts += "$label=[${at[0]},${at[1]}][${at[0] + v.width},${at[1] + v.height}]" + (if (clipped) "clipped" else "") +
                ",dp=$sizeDp" + (if (short) ",short" else "")
        }
        val line = parts.joinToString("|")
        if (line == lastControls) return
        lastControls = line
        android.util.Log.i("LiveScreen", "controls $line")
    }

    private var lastState: String? = null
    private var lastStateCamera: String? = null

    /**
     * Debug builds only: one line per change of what the screen says, so the emulator script can check that a
     * screenshot shows the state its name claims (lead, run 51862616491: five "sending" shots said Not live). Only
     * the screen's own words; no ids, tokens or addresses.
     */
    private fun stateLine(s: Screen, noPictureWhy: String?, note: String?) {
        if (!studio.conspect.cast.tv.BuildConfig.DEBUG) return
        val line = "chip=${s.chip.text}|pill=${s.chip.pill ?: "-"}|rec=${s.rec ?: "-"}|picture=${if (noPictureWhy == null) "shown" else noPictureWhy}" +
            "|banner=${note ?: "-"}|buttons=${s.buttons.joinToString("/") { it.label }}"
        // Lead (run 51973343466): a camera switch leaves the words as they were, so the line is said again for the new
        // camera (the probe reads it after the switch, from a cleared log).
        val cam = previewCameraId()
        if (line == lastState && cam == lastStateCamera) return
        if (cam != lastStateCamera) lastControls = null // the controls line follows with it (same pid, fresh line)
        lastState = line; lastStateCamera = cam
        android.util.Log.i("LiveScreen", "state $line")
    }

    /** "ISO 1080p30 · 5 Mb/s" and the time left on this phone's free space (IsoCapacity's estimate). */
    private fun isoLine(mic: Boolean, fixture: Boolean = false): String {
        val free = if (fixture) 1_000_000_000L else runCatching { noBackupFilesDir.usableSpace }.getOrNull()
        val secs = free?.let { studio.conspect.cast.tv.iso.IsoCapacity.secondsLeft(it, mic) }
        val left = when {
            secs == null -> "Free space unknown"
            secs >= 3600 -> "${secs / 3600} h ${secs / 60 % 60} min free"
            else -> "${secs / 60} min free"
        }
        return "ISO · ${studio.conspect.cast.tv.iso.IsoCapacity.VIDEO_BITS / 1_000_000} Mb/s\n$left"
    }

    /**
     * One slot of the board: a round control with its drawn icon, the label under it. Go live is larger, with its
     * label inside under the arrow. States: enabled (outlined), active (ring brighter), disabled (dim, says why in the
     * label), pressed (a ripple-like fill), amber (muted / in call).
     */
    /** [beside]: the label stands beside the control (one landscape column); otherwise under it. */
    private fun slot(controls: Controls, index: Int, sizes: LiveLayout.SlotSizes, slotDp: Int, beside: Boolean = side,
                     labelLines: Int = 3, labelHpx: Float = Float.MAX_VALUE): View {
        val b = controls.buttons[index]
        val cell = LinearLayout(this).apply {
            orientation = if (beside) LinearLayout.HORIZONTAL else LinearLayout.VERTICAL
            gravity = if (beside) Gravity.CENTER_VERTICAL else Gravity.CENTER_HORIZONTAL
        }
        fun current() = shownCells[index]?.cell === cell && cell.isAttachedToWindow
        val size = dp(if (b.primary) sizes.primary else sizes.control)
        val ink = when { !b.enabled -> DIM; b.amber -> AMBER; else -> WHITE }
        val control: View = if (b.hold) HoldButton(this, if (b.slot == Slot.STOP_LIVE) RED else WHITE,
            onHeld = { if (current()) held(b.slot, controls.target) },
            onAccessibleClick = { if (current()) confirm(b.slot, controls.target) }).apply {
            glyph = if (b.slot == Slot.STOP_ISO) HoldButton.Glyph.STOP_ISO else HoldButton.Glyph.STOP_LIVE
            contentDescription = b.label
        } else LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER
            isClickable = b.enabled; isFocusable = b.enabled; isEnabled = b.enabled
            if (b.slot == Slot.RECORD_ISO) isSelected = b.active
            contentDescription = b.spokenLabel + if (!b.enabled) ", unavailable" else ""
            val fill = when { b.primary && b.enabled -> BLUE; b.primary -> CONTROL; b.amber -> 0x33ffc05b; else -> CONTROL }
            val ring = when { b.primary && b.enabled -> BLUE; !b.enabled -> CONTROL_LINE; b.amber -> AMBER; b.active -> WHITE; else -> CONTROL_LINE }
            val normal = outline(fill, ring, 48, if (b.active || b.amber) 3 else 2)
            val pressed = outline(if (b.primary) BLUE_PRESSED else CONTROL_PRESSED, ring, 48, 3)
            background = android.graphics.drawable.StateListDrawable().apply {
                addState(intArrayOf(android.R.attr.state_pressed), pressed); addState(intArrayOf(), normal)
            }
            alpha = if (b.enabled) 1f else 0.55f
            val glyphInk = if (b.primary && b.enabled) BG else ink
            if (b.slot == Slot.RECORD_ISO) {
                // Board r4-04: a white disc in a ring; a dark disc when the ISO cannot record.
                addView(View(context).apply { background = icon(R.drawable.ic_record, 40, if (b.enabled) WHITE else CONTROL_LINE) },
                    LinearLayout.LayoutParams(dp(40), dp(40)))
            } else addView(View(context).apply { background = icon(res(b.icon ?: Icon.MIC), if (b.primary) 30 else 26, glyphInk) },
                LinearLayout.LayoutParams(dp(if (b.primary) 30 else 26), dp(if (b.primary) 30 else 26)))
            if (b.icon == Icon.SPINNER) (getChildAt(0)).animate().rotationBy(360f * 1000).setDuration(1_000L * 1000)
                .setInterpolator(android.view.animation.LinearInterpolator()).start()
            setOnClickListener { if (current()) tap(b.slot) }
        }
        // Equal cells: each control centred in a box as tall as the largest one, so tops and labels line up.
        val box = FrameLayout(this)
        box.addView(control, FrameLayout.LayoutParams(size, size, Gravity.CENTER))
        val boxSide = dp(maxOf(sizes.primary, sizes.control))
        cell.addView(box, if (beside) LinearLayout.LayoutParams(boxSide, boxSide).apply { marginStart = dp(2) } else LinearLayout.LayoutParams(MATCH_PARENT, boxSide))
        // Keep labels outside every fixed-size control, including Go live.
        // The label wraps between words only (lead: "Rec/ord/ISO" at font scale 2.0): shrunk until each word fits.
        cell.addView(label(13f, ink, true).apply {
            text = b.label; gravity = if (beside) Gravity.START or Gravity.CENTER_VERTICAL else Gravity.CENTER
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            // Kept inside its own slot with a gap to the next (lead: "Mic on" ran into "to stop" at font 2.0): the
            // whole label must fit [room] in at most 3 lines, words unbroken, so no line can spill into a neighbour.
            val room = dp(if (beside) slotDp - maxOf(sizes.primary, sizes.control) - 8 else slotDp - 10).toFloat()
            val probe = android.graphics.Paint(paint)
            // Never below LABEL_FLOOR_DP (lead: smaller text is no answer for someone who asked for large text). If
            // the full label cannot fit at the floor, its shorter form is tried; the spoken name stays the full one.
            val floor = dp(LiveLayout.LABEL_FLOOR_DP).toFloat()
            val factor = probe.fontMetrics.let { (it.descent - it.ascent) / probe.textSize }
            val height = if (labelHpx == Float.MAX_VALUE) Float.MAX_VALUE else labelHpx
            fun plan(t: String) = LiveLayout.labelPlan(t, room, height, maxOf(textSize, floor), floor, labelLines, factor) { w, sz ->
                probe.textSize = sz; probe.measureText(w) }
            var p = plan(b.label)
            if (!p.fits) LiveLayout.shortLabel(b.label)?.let { short -> plan(short).takeIf { it.fits }?.let { p = it; text = short } }
            val px = p.px
            if (labelHpx != Float.MAX_VALUE) includeFontPadding = false
            setTextSize(TypedValue.COMPLEX_UNIT_PX, px)
            maxLines = labelLines
            shownCells[index] = ShownCell(cell, b.label, control, this)
            if (!beside) setPadding(dp(3), 0, dp(3), 0)
        }, (if (beside) LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f).apply { marginStart = dp(8) }
            else LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT)).apply {
                if (!beside) topMargin = dp(if (labelHpx == Float.MAX_VALUE) 6 else LiveLayout.LABEL_GAP_DP) })
        return cell
    }

    // ---- actions -------------------------------------------------------------------------------------------------

    private fun tap(slot: Slot) {
        if (layoutFixture != null) return
        when (slot) {
            Slot.GO_LIVE -> goLive()
            Slot.MIC -> if (service?.state()?.mode is LiveMode.Running) service?.toggleMute() else { wantMic = !wantMic; render() }
            Slot.RECORD_ISO -> if (service?.state()?.mode is LiveMode.Running) Unit else { wantIso = !wantIso; render() }
            Slot.RETURN -> if (service?.state()?.mode is LiveMode.Running) {
                val current = (service?.state()?.mode as? LiveMode.Running)?.intent?.returnOn ?: returnOn
                service?.setReturn(!current)
                if (otherBroadcast() == null) returnOn = !current
                render()
            } else { returnOn = !returnOn; render() }
            Slot.SWITCH -> switchCamera()
            // Hold buttons act on the hold (or the accessible confirm).
            Slot.STOP_LIVE, Slot.STOP_ISO -> {}
        }
    }

    private fun held(slot: Slot, target: BroadcastTarget?) {
        if (!resumed || target == null || target != broadcastTarget()) return
        val running = target.service.state().mode as? LiveMode.Running ?: return
        when (slot) {
            Slot.STOP_LIVE -> if (running.live) target.service.stopLive()
            Slot.STOP_ISO -> if (running.iso) target.service.stopIso()
            else -> {}
        }
    }

    /** Assistive technology cannot hold: it gets a plain confirm, with Keep sending as the default. */
    private fun confirm(slot: Slot, target: BroadcastTarget?) {
        if (!resumed || target == null || target != broadcastTarget()) return
        val live = slot == Slot.STOP_LIVE
        val running = service?.state()?.mode as? LiveMode.Running
        stopConfirmation?.dismiss()
        stopConfirmation = AlertDialog.Builder(this)
            .setTitle(if (live) "Stop live now?" else "Stop recording now?")
            .setMessage(if (live) (if (running?.iso == true) "Recording continues." else "Nothing more is sent.")
                else if (running?.live == true) "The take is saved. Live continues." else "The take is saved.")
            .setPositiveButton(if (live) "Stop live now" else "Stop recording") { _, _ -> held(slot, target) }
            .setNegativeButton(if (live) "Keep sending" else "Keep recording", null)
            .show()
    }

    private fun goLive() {
        if ((service?.state()?.mode as? LiveMode.Running)?.iso == true) return
        // Another studio's broadcast is running (the screen may not have bound to it yet): nothing starts over it.
        if (otherBroadcast() != null) { render(); return }
        val engine = intent.getStringExtra(EXTRA_ENGINE) ?: return
        val obj = intent.getStringExtra(EXTRA_OBJECT) ?: return
        // Recheck on every entry, including permission callbacks. A restored screen has no publish session.
        if (!studio.conspect.cast.tv.live.service.LiveConnection.installForStart(engine, obj)) {
            if (studio.conspect.cast.tv.live.service.LiveConnection.isConnecting(engine, obj)) {
                AlertDialog.Builder(this).setMessage("Wait for the connection to finish, then try Go live again.")
                    .setPositiveButton("OK", null).show()
                return
            }
            AlertDialog.Builder(this).setMessage("Connect to the studio again to go live.")
                .setPositiveButton("Connect") { _, _ -> startActivity(Intent(this, AccountActivity::class.java)); finish() }
                .setNegativeButton("Not now", null).show()
            return
        }
        val cameraGranted = checkSelfPermission(Manifest.permission.CAMERA) == android.content.pm.PackageManager.PERMISSION_GRANTED
        val cameraAsked = ReadinessProbe.askedBefore(this, Manifest.permission.CAMERA)
        // After a camera denial, Go live can honor the screen's mic-only offer rather than ask again.
        val sendCamera = PermissionAsk.cameraForStart(wantCamera, cameraGranted, cameraAsked, useMic)
        val missing = buildList {
            if (sendCamera && !cameraGranted) add(Manifest.permission.CAMERA)
            if (useMic && checkSelfPermission(Manifest.permission.RECORD_AUDIO) != android.content.pm.PackageManager.PERMISSION_GRANTED) add(Manifest.permission.RECORD_AUDIO)
        }
        if (missing.isNotEmpty()) {
            if (missing.any { PermissionAsk.of(false, ReadinessProbe.askedBefore(this, it), shouldShowRequestPermissionRationale(it)) == Ask.SETTINGS }) {
                settings(appDetails())
                return
            }
            ReadinessProbe.markAsked(this, missing.toTypedArray())
            requestPermissions(missing.toTypedArray(), REQ_PERMS); return
        }
        if (!notificationsAnswered && Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != android.content.pm.PackageManager.PERMISSION_GRANTED) {
            // Asked at the tap, before going live: the interrupted alert and the shade's Stop depend on it.
            val notifications = arrayOf(Manifest.permission.POST_NOTIFICATIONS)
            ReadinessProbe.markAsked(this, notifications)
            requestPermissions(notifications, REQ_NOTIF); return
        }
        val chain = studio.conspect.cast.tv.live.service.LiveConnection.chain()
        if (chain != null && chain.nearForGoLive && !chainAnswered) {
            AlertDialog.Builder(this)
                .setMessage("${chain.text}\nA broadcast that is running keeps sending; after the limit it cannot reconnect until you sign in.")
                .setPositiveButton("Go live") { _, _ -> chainAnswered = true; goLive() }
                .setNegativeButton("Not now", null).show()
            return
        }
        if (!sendCamera && !useMic) return
        ended = null; awayNote = null; outcomeNote = null
        OutcomeStore(LiveService.outcomeFile(this)).clear()
        val i = LiveIntent(engine, obj, camera = sendCamera, mic = useMic, iso = sendCamera && wantIso, returnOn = returnOn,
            startedAtMs = System.currentTimeMillis(), destination = intent.getStringExtra(EXTRA_DESTINATION), cameraId = chosenCamera.takeIf { sendCamera })
        // The preview camera hands the device (and the camera gate) to the live camera, which shows on the same surface.
        previewCamera.detach()
        val svc = Intent(this, LiveService::class.java).setAction(LiveService.ACTION_START).putExtra(LiveService.EXTRA_INTENT, i.toJson())
        if (Build.VERSION.SDK_INT >= 26) startForegroundService(svc) else startService(svc)
        intent.removeExtra(EXTRA_INTERRUPTED)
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
        else if (code == REQ_FIX) { render(); readiness() }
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
        if (layoutFixture != null) return
        val rows = Readiness.rows(ReadinessProbe.facts(this, wantCamera = wantCamera, wantMic = useMic, wantIso = wantIso))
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

    /**
     * Lead (#1070): "Allow" is never a dead tap. Not asked yet, or denied once, gets Android's prompt; denied for
     * good (Android shows no prompt then) gets the app's settings page. What we asked is remembered: Android says
     * "no rationale" both before the first request and after a permanent denial.
     */
    private fun ask(permission: String) {
        val granted = checkSelfPermission(permission) == android.content.pm.PackageManager.PERMISSION_GRANTED
        when (PermissionAsk.of(granted, ReadinessProbe.askedBefore(this, permission), shouldShowRequestPermissionRationale(permission))) {
            Ask.PROMPT -> { ReadinessProbe.markAsked(this, arrayOf(permission)); requestPermissions(arrayOf(permission), REQ_FIX) }
            Ask.SETTINGS -> settings(appDetails())
            null -> render()
        }
    }

    private fun appDetails() = Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:$packageName"))

    private fun notificationSettings() = settings(
        if (Build.VERSION.SDK_INT >= 26) Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, packageName)
        else appDetails())

    /** Back from settings, the readiness list opens again with the rows read anew (lead: updated at once). */
    private var backFromSettings = false

    /** A settings page, else the app's details page, else one line saying where it is: never a silent tap. */
    private fun settings(i: Intent) {
        for (intent in listOf(i, appDetails())) {
            if (runCatching { startActivity(intent) }.isSuccess) { backFromSettings = true; return }
        }
        AlertDialog.Builder(this).setMessage(SETTINGS_PATH).setPositiveButton("OK", null).show()
    }

    private fun fix(f: Fix) {
        when (f) {
            Fix.GRANT_CAMERA -> ask(Manifest.permission.CAMERA)
            Fix.GRANT_MIC -> ask(Manifest.permission.RECORD_AUDIO)
            Fix.GRANT_NOTIFICATIONS -> if (Build.VERSION.SDK_INT >= 33) ask(Manifest.permission.POST_NOTIFICATIONS) else notificationSettings()
            Fix.NOTIFICATION_SETTINGS -> notificationSettings()
            Fix.ALLOW_BACKGROUND -> if (Build.VERSION.SDK_INT >= 23) {
                @android.annotation.SuppressLint("BatteryLife")
                val i = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:$packageName"))
                settings(i)
            }
            Fix.DATA_SAVER -> if (Build.VERSION.SDK_INT >= 24)
                settings(Intent(Settings.ACTION_IGNORE_BACKGROUND_DATA_RESTRICTIONS_SETTINGS, Uri.parse("package:$packageName")))
            Fix.OPEN_GUIDE -> settings(Intent(Intent.ACTION_VIEW, Uri.parse("https://dontkillmyapp.com/" + Build.MANUFACTURER.lowercase())))
            Fix.MARK_DONE -> ReadinessProbe.markMakerDone(this)
            Fix.NONE -> {}
        }
    }
}
