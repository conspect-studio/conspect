package studio.conspect.cast.tv.link

import android.app.Activity
import android.app.UiModeManager
import android.content.Context
import android.content.Intent
import android.content.res.Configuration
import android.os.Build
import android.os.Bundle
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import studio.conspect.cast.tv.live.service.LiveService

/**
 * Phone/tablet launcher shell (and, by explicit component, the TV shell). Local state only: there is no network,
 * storage or sensor code here, so the release runtime is always unlinked and says it is unconfigured until the
 * accepted web contract (conspect-studio/web#580) exists. Cast LAUNCH/LOAD and the TV launcher stay on MainActivity.
 */
open class ShellActivity : Activity() {
    private var state = LinkState()
    private var reviewing = false
    private val inApproval get() = reviewing && state.phase == Phase.PENDING
    private var unregisterBack: (() -> Unit)? = null
    private lateinit var screen: ShellScreen

    /** Debug builds override this with labelled non-live fixtures. The release default is empty. */
    protected open fun initialState(): LinkState = LinkState()
    protected open val captureAvailable: Boolean get() = false
    protected open val simulated: Boolean get() = false
    protected open fun initiallyReviewing(): Boolean = false

    private fun formFactor(): FormFactor {
        val ui = getSystemService(Context.UI_MODE_SERVICE) as UiModeManager
        return when {
            ui.currentModeType == Configuration.UI_MODE_TYPE_TELEVISION -> FormFactor.TV
            resources.configuration.smallestScreenWidthDp >= 600 -> FormFactor.TABLET
            else -> FormFactor.PHONE
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val form = formFactor()
        state = initialState()
        reviewing = initiallyReviewing()
        screen = ShellScreen(this, form, captureAvailable, onReview = { reviewing = true; draw() }, simulated = simulated,
            onOfflineSetup = {
                // Never forward launch extras, deep links or grants to the private setup screen.
                startActivity(Intent().setClassName(this, "$packageName.iso.ui.IsoActivity"))
            }, onSignIn = { startActivity(Intent(this, studio.conspect.cast.tv.live.ui.AccountActivity::class.java)) }) { dispatch(it) }
        setContentView(screen.root)
        draw()
        if (!resumeIfTapped(intent)) openExistingBroadcast()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        when (liveLaunchRoute(intent.action)) {
            LiveLaunchRoute.EXISTING_BROADCAST -> openExistingBroadcast()
            LiveLaunchRoute.RESUME, LiveLaunchRoute.SIGN_IN_RESUME -> resumeIfTapped(intent)
        }
    }

    /** "Broadcast interrupted, tap to resume": the tap is the user's start, made from this visible activity (#1070). */
    private fun resumeIfTapped(i: Intent?): Boolean {
        if (liveLaunchRoute(i?.action) == LiveLaunchRoute.SIGN_IN_RESUME) {
            // Session lost and sign-in refused: open the live screen for the running broadcast with sign-in asked.
            // After sign-in, LiveConnection.signedIn() renews the session and the held legs resume by themselves
            // (same destination, no second tap). The ISO never stopped.
            i?.action = null
            val kept = studio.conspect.cast.tv.live.service.LiveIntentStore(
                studio.conspect.cast.tv.live.service.LiveService.intentFile(this)).load() ?: return true
            startActivity(Intent(this, studio.conspect.cast.tv.live.ui.LiveActivity::class.java)
                .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_ENGINE, kept.engineId)
                .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_OBJECT, kept.objectId)
                .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_DESTINATION, kept.destination)
                .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_SIGN_IN, true))
            return true
        }
        if (liveLaunchRoute(i?.action) != LiveLaunchRoute.RESUME) return false
        i?.action = null
        val kept = studio.conspect.cast.tv.live.service.LiveIntentStore(
            studio.conspect.cast.tv.live.service.LiveService.intentFile(this)).load()
        fun openLive() = startActivity(Intent(this, studio.conspect.cast.tv.live.ui.LiveActivity::class.java)
            .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_ENGINE, kept?.engineId)
            .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_OBJECT, kept?.objectId)
            .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_DESTINATION, kept?.destination))
        // Nothing stored (already stopped, or cleared): nothing to resume and no service to start (lead: a
        // startForegroundService the service then cannot keep is a process kill).
        if (kept == null) return true
        // Too late to resume (run 9e82f26c, late-tap: the service decided "open the preview" but only an activity can,
        // and none did). This visible activity opens the live screen itself, with the ending recorded first so the
        // screen says the broadcast ENDED. Nothing is captured, so no foreground service (lead: no camera/mic
        // indicator, no live notification): a plain start only cancels the alert and clears the intent.
        if (studio.conspect.cast.tv.live.service.LiveController.resumeOpensPreview(kept, System.currentTimeMillis())) {
            runCatching {
                studio.conspect.cast.tv.live.service.OutcomeStore(studio.conspect.cast.tv.live.service.LiveService.outcomeFile(this))
                    .record(studio.conspect.cast.tv.live.service.OutcomeRecord(studio.conspect.cast.tv.live.service.Outcome.INTERRUPTED,
                        kept.startedAtMs, kept.aliveAtMs, everSent = kept.sent))
            }
            openLive()
            runCatching { startService(Intent(this, studio.conspect.cast.tv.live.service.LiveService::class.java)
                .setAction(studio.conspect.cast.tv.live.service.LiveService.ACTION_LATE_TAP)) }
            return true
        }
        // A permission turned off since the broadcast (revoking kills the process; then the alert, then this tap):
        // the live screen says what is missing and offers the fix; no foreground start that would be refused.
        val camOk = !kept.camera || checkSelfPermission(android.Manifest.permission.CAMERA) == android.content.pm.PackageManager.PERMISSION_GRANTED
        val micOk = !kept.mic || checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) == android.content.pm.PackageManager.PERMISSION_GRANTED
        if (!camOk || !micOk) {
            android.util.Log.i("LiveService", "resume not started: ${if (!camOk) "camera" else "microphone"} permission off")
            openLive()
            return true
        }
        // No rig in this process (the kill took the connected session with it): resuming would show a broadcast that
        // cannot send. Open the live screen for the same studio instead; it asks to connect again. The persisted
        // intent stays, so the window still counts from the original time.
        if (!studio.conspect.cast.tv.live.service.LiveConnection.installForStart(kept.engineId, kept.objectId)) {
            openLive()
            return true
        }
        val svc = Intent(this, studio.conspect.cast.tv.live.service.LiveService::class.java)
            .setAction(studio.conspect.cast.tv.live.service.LiveService.ACTION_RESUME_TAP)
        runCatching { if (Build.VERSION.SDK_INT >= 26) startForegroundService(svc) else startService(svc) }
        return true
    }

    // Bringing the task forward need not deliver a new intent. Back from Live must not bounce straight back in.
    override fun onResume() {
        super.onResume()
        if (showReturn != LiveService.activeBroadcast) draw()
    }

    private var showReturn = false

    /** The ordinary live-notification/launcher route only reveals the running broadcast; it never starts media. */
    internal fun openExistingBroadcast(): Boolean {
        if (!LiveService.activeBroadcast) return false
        val kept = LiveService.activeIntent ?: try {
            studio.conspect.cast.tv.live.service.LiveIntentStore(LiveService.intentFile(this)).load()
        } catch (_: Exception) { null } ?: return false
        startActivity(Intent(this, studio.conspect.cast.tv.live.ui.LiveActivity::class.java)
            .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_ENGINE, kept.engineId)
            .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_OBJECT, kept.objectId)
            .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_DESTINATION, kept.destination))
        return true
    }

    private fun draw() {
        // Leave system Back untouched outside review. Only a committed gesture dispatches Back.
        if (!inApproval) {
            clearApprovalBack()
        } else if (Build.VERSION.SDK_INT >= 33 && unregisterBack == null) {
            val dispatcher = onBackInvokedDispatcher
            val callback = OnBackInvokedCallback { if (inApproval) leaveApproval() }
            dispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, callback)
            unregisterBack = { dispatcher.unregisterOnBackInvokedCallback(callback) }
        }
        showReturn = LiveService.activeBroadcast
        screen.render(state, inApproval, onReturn = if (showReturn) {
            { if (!openExistingBroadcast()) draw() }
        } else null)
    }

    private fun clearApprovalBack() {
        unregisterBack?.invoke()
        unregisterBack = null
    }

    private fun dispatch(e: LinkEvent) {
        val before = state
        val t = LinkMachine.reduce(state, e)
        state = t.state
        for (fx in t.effects) when (fx) {
            is LinkEffect.LeaveApproval -> reviewing = false
            else -> Unit // no media, sensor, storage or network side effect exists in this slice
        }
        // Review-only events never rebuild the viewport: the live tracker would otherwise be replaced mid-callback.
        if (e is LinkEvent.ItemsRevealed || e is LinkEvent.ReviewReset) { screen.updateAccept(state.canAccept); return }
        if (state != before || t.effects.isNotEmpty()) { if (state.phase != Phase.PENDING) reviewing = false; draw() }
    }

    /** Back never approves: on the approval screen it leaves with the link pending (TV) or the rights unchanged (phone). */
    // API 23–32 fallback. draw() registers the platform callback only during review on API 33+.
    @android.annotation.SuppressLint("GestureBackNavigation")
    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        if (inApproval) leaveApproval() else super.onBackPressed()
    }

    private fun leaveApproval() {
        val tv = formFactor() == FormFactor.TV
        dispatch(LinkEvent.Back(if (tv) BackKind.TV else BackKind.PHONE))
    }

    override fun onDestroy() {
        clearApprovalBack()
        screen.detach()
        super.onDestroy()
    }

    /** Leaving the foreground, including the screen locking, ends any share. Nothing resumes on return. */
    override fun onStop() {
        dispatch(LinkEvent.Stop(StopReason.BACKGROUND))
        super.onStop()
    }
}
