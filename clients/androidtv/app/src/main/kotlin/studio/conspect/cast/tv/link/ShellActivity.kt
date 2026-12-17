package studio.conspect.cast.tv.link

import android.app.Activity
import android.app.UiModeManager
import android.content.Context
import android.content.Intent
import android.content.res.Configuration
import android.os.Bundle
import android.view.KeyEvent

/**
 * Phone/tablet launcher shell (and, by explicit component, the TV shell). Local state only: there is no network,
 * storage or sensor code here, so the release runtime is always unlinked and says it is unconfigured until the
 * accepted web contract (conspect-studio/web#580) exists. Cast LAUNCH/LOAD and the TV launcher stay on MainActivity.
 */
open class ShellActivity : Activity() {
    private var state = LinkState()
    private var reviewing = false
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
            }) { dispatch(it) }
        setContentView(screen.root)
        draw()
    }

    private fun draw() = screen.render(state, reviewing && state.phase == Phase.PENDING)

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
    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        if (reviewing && state.phase == Phase.PENDING) {
            val tv = formFactor() == FormFactor.TV
            dispatch(LinkEvent.Back(if (tv) BackKind.TV else BackKind.PHONE))
        } else super.onBackPressed()
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean = super.onKeyDown(keyCode, event)

    /** Leaving the foreground, including the screen locking, ends any share. Nothing resumes on return. */
    override fun onDestroy() {
        screen.detach()
        super.onDestroy()
    }

    override fun onStop() {
        dispatch(LinkEvent.Stop(StopReason.BACKGROUND))
        super.onStop()
    }
}
