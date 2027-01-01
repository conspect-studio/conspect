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
        if (!resumeIfTapped(intent) && savedInstanceState == null) openExistingBroadcast()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        when (liveLaunchRoute(intent.action)) {
            LiveLaunchRoute.EXISTING_BROADCAST -> openExistingBroadcast()
            LiveLaunchRoute.RESUME, LiveLaunchRoute.SIGN_IN_RESUME -> resumeIfTapped(intent)
        }
    }

    /** An interruption tap opens the screen. Only Go live starts a new broadcast. */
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
        val interrupted = !LiveService.activeBroadcast
        fun openLive() = startActivity(Intent(this, studio.conspect.cast.tv.live.ui.LiveActivity::class.java)
            .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_INTERRUPTED, interrupted)
            .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_ENGINE, kept?.engineId)
            .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_OBJECT, kept?.objectId)
            .putExtra(studio.conspect.cast.tv.live.ui.LiveActivity.EXTRA_DESTINATION, kept?.destination))
        // Nothing stored (already stopped, or cleared): nothing to resume and no service to start (lead: a
        // startForegroundService the service then cannot keep is a process kill).
        if (kept == null) return true
        // A generic interruption alert is not consent to restart capture, even after a fresh connection.
        if (interrupted) {
            runCatching {
                studio.conspect.cast.tv.live.service.OutcomeStore(LiveService.outcomeFile(this))
                    .record(studio.conspect.cast.tv.live.service.OutcomeRecord.afterDeath(
                        studio.conspect.cast.tv.live.service.Outcome.INTERRUPTED, kept, kept.aliveAtMs))
            }
            runCatching { startService(Intent(this, LiveService::class.java)
                .setAction(LiveService.ACTION_LATE_TAP).putExtra("interruptedStart", kept.startedAtMs)) }
        }
        openLive()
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
