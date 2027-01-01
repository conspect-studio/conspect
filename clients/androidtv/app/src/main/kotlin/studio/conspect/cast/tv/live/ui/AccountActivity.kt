package studio.conspect.cast.tv.live.ui

import android.app.Activity
import android.content.Intent
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.browser.customtabs.CustomTabsIntent
import studio.conspect.cast.tv.live.account.AccessTokens
import studio.conspect.cast.tv.live.account.AccountApi
import studio.conspect.cast.tv.live.account.AccountRefused
import studio.conspect.cast.tv.live.account.AccountSession
import studio.conspect.cast.tv.live.account.ConnectedPublish
import studio.conspect.cast.tv.live.account.EngineEntry
import studio.conspect.cast.tv.live.account.InstallationId
import studio.conspect.cast.tv.live.account.KeystoreKey
import studio.conspect.cast.tv.live.account.PublishObject
import studio.conspect.cast.tv.live.account.RedirectHandoff
import studio.conspect.cast.tv.live.account.SignIn
import studio.conspect.cast.tv.live.service.LiveConnection
import studio.conspect.cast.tv.live.account.shouldNotifyLiveResume
import studio.conspect.cast.tv.live.session.HttpsEngineHttp
import studio.conspect.cast.tv.live.session.RenewOutcome
import java.io.File
import kotlin.math.roundToInt

/**
 * The connected flow (#1070, board r3-01): sign in (Custom Tab, PKCE), choose an engine, choose what to send, connect,
 * then the live screen for that engine and object. Also the redirect target of `studio.conspect.cast.tv:/oauth2/callback`
 * (singleTask), and the "Sign in to keep sending" path ([EXTRA_RESUME]: after sign-in, straight back to live).
 * Network calls run on one background thread; no token, ticket or URL is ever logged or shown.
 */
class AccountActivity : Activity() {
    companion object {
        /** Return to the running broadcast after sign-in (no engine list, no second tap). */
        const val EXTRA_RESUME = "resume"
        // Preserve sign-out/startup order when Android recreates this Activity.
        private val accountLifecycle = java.util.concurrent.Executors.newSingleThreadExecutor { Thread(it, "account-lifecycle") }
    }

    private val main = Handler(Looper.getMainLooper())
    private val http by lazy { HttpsEngineHttp(null) }
    private val signIn by lazy { SignIn(http, File(noBackupFilesDir, "signin-pending.json")) }
    private val tokens: AccessTokens by lazy { AccountSession.shared { AccessTokens(http, KeystoreKey.store(this)) } }
    private val api by lazy { AccountApi(http) }
    private lateinit var body: LinearLayout
    private val resume get() = exchange.handoff.resumeRequested
    private enum class Outcome { SAVED, SAVE_FAILED, CANCELLED, REFUSED, UNREACHABLE }
    private class Exchange {
        val handoff = RedirectHandoff<Outcome>()
    }
    private lateinit var exchange: Exchange
    private var started = false

    override fun onRetainNonConfigurationInstance(): Any = exchange

    override fun onStart() {
        super.onStart()
        started = true
        if (exchange.handoff.active) exchange.handoff.attach(deliverRedirect)
    }

    override fun onStop() {
        started = false
        exchange.handoff.detach(deliverRedirect)
        super.onStop()
    }
    /** Moves when the screen is taken over; a background result from an earlier one is dropped. Main thread only. */
    private var screen = 0
    private var preparingSignIn: Any? = null // main thread only
    @Volatile private var destroyed = false
    private val alive get() = !destroyed && !isFinishing && !isDestroyed

    override fun onDestroy() {
        destroyed = true
        if (::exchange.isInitialized && !isChangingConfigurations && exchange.handoff.active) {
            val account = tokens
            val explicitResume = resume
            exchange.handoff.attach { outcome ->
                if (outcome == Outcome.SAVED && shouldNotifyLiveResume(explicitResume, LiveConnection.runningOwner, account.currentSubject)) {
                    LiveConnection.signedIn()
                }
                true
            }
        }
        super.onDestroy()
    }

    private fun dp(v: Int) = (v * resources.displayMetrics.density).roundToInt()

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        exchange = lastNonConfigurationInstance as? Exchange ?: Exchange()
        exchange.handoff.requestResume(intent.getBooleanExtra(EXTRA_RESUME, false) || (state?.getBoolean("resume") ?: false))
        LiveConnection.account = tokens
        body = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(24), dp(24), dp(24), dp(24)) }
        setContentView(ScrollView(this).apply { setBackgroundColor(BG); fitsSystemWindows = true; addView(body) })
        if (!handleRedirect(intent)) {
            if (exchange.handoff.active) showExchange() else start()
        }
    }

    override fun onSaveInstanceState(out: Bundle) { super.onSaveInstanceState(out); out.putBoolean("resume", resume) }

    /**
     * singleTask: a running broadcast's sign-in request reaches the screen that is already open. The browser callback
     * comes first; while its exchange runs, its result honours the request. Otherwise the screen starts over.
     */
    override fun onNewIntent(i: Intent) {
        super.onNewIntent(i); setIntent(i)
        val asked = i.getBooleanExtra(EXTRA_RESUME, false)
        exchange.handoff.requestResume(asked)
        if (handleRedirect(i) || !asked || exchange.handoff.active) return
        screen++
        preparingSignIn = null
        body.removeAllViews(); body.addView(text("Checking sign-in…", 17f, MUTED).apply { setPadding(0, dp(96), 0, 0) })
        start()
    }

    private fun start() {
        val mine = screen
        accountLifecycle.execute {
            tokens.publishCachedChainSnapshot()
            val result = tokens.startupAccess()
            tokens.refreshChainSnapshot()
            main.post {
                if (mine != screen || !alive) return@post
                when (result) {
                    is ConnectedPublish.AccessResult.Token, ConnectedPublish.AccessResult.Unreachable ->
                        continueSignedIn()
                    ConnectedPublish.AccessResult.RefreshRefused -> signedOut(null)
                    null -> retrySignOut()
                }
            }
        }
    }

    /** Off the main thread, then back. */
    private fun io(work: () -> Unit) = Thread({ work() }, "account").start()

    // ---- signed out -------------------------------------------------------------------------------------------

    private fun signedOut(note: String?) {
        body.removeAllViews()
        body.addView(text("Conspect", 30f, bold = true).apply { gravity = Gravity.CENTER; setPadding(0, dp(96), 0, dp(8)) })
        body.addView(text("Sign in to connect to your engines", 17f, MUTED).apply { gravity = Gravity.CENTER })
        if (resume && LiveConnection.runningOwner != null) {
            body.addView(text("To resume your broadcast, sign in with the original account, " +
                "the one that started it.", 15f, WARN).apply { gravity = Gravity.CENTER; setPadding(0, dp(16), 0, 0) })
        }
        note?.let { body.addView(text(it, 15f, WARN).apply { gravity = Gravity.CENTER; setPadding(0, dp(16), 0, 0) }) }
        body.addView(button("Sign in with Conspect", primary = true) { openSignIn() }, lp(top = 64))
        body.addView(text("Opens a browser tab to sign in.", 14f, MUTED).apply { gravity = Gravity.CENTER; setPadding(0, dp(8), 0, 0) })
    }

    override fun onPause() {
        if (preparingSignIn != null) {
            preparingSignIn = null
            if (alive) signedOut(null)
        }
        super.onPause()
    }

    private fun openSignIn() {
        val request = Any()
        preparingSignIn = request
        body.removeAllViews()
        body.addView(text("Preparing sign-in…", 17f, MUTED))
        // Serialize pending-file writes across a pause, recreation and a new tap.
        accountLifecycle.execute {
            val url = runCatching { signIn.begin() }.getOrNull()
            main.post {
                if (!alive || preparingSignIn !== request) return@post
                preparingSignIn = null
                signedOut(if (url == null) "Could not prepare sign-in on this device. Try again." else null)
                if (url != null) launchSignIn(url)
            }
        }
    }

    private fun launchSignIn(url: String) {
        runCatching { CustomTabsIntent.Builder().setShowTitle(true).build().launchUrl(this, Uri.parse(url)) }
            .onFailure { runCatching { startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url))) }
                .onFailure { signedOut("No browser on this device can open the sign-in page.") } }
    }

    private fun showExchange() {
        preparingSignIn = null
        screen++
        body.removeAllViews(); body.addView(text("Signing in…", 17f, MUTED).apply { setPadding(0, dp(96), 0, 0) })
        if (started) exchange.handoff.attach(deliverRedirect)
    }

    private val deliverRedirect: (Outcome) -> Boolean = result@{ outcome ->
        if (!started || !alive || isChangingConfigurations) return@result false
        when (outcome) {
            Outcome.SAVED -> continueSignedIn()
            Outcome.SAVE_FAILED -> signedOut("Could not save this sign-in on this device. Try again.")
            Outcome.CANCELLED -> signedOut(null)
            Outcome.REFUSED -> signedOut("Sign-in did not complete. Try again.")
            Outcome.UNREACHABLE -> signedOut("Could not reach Conspect. Check the connection and try again.")
        }
        true
    }

    private fun handleRedirect(i: Intent?): Boolean {
        val uri = i?.data?.toString() ?: return false
        if (!signIn.isCallback(uri)) return false
        i.data = null
        val handoff = exchange.handoff
        val id = android.util.Base64.encodeToString(java.security.MessageDigest.getInstance("SHA-256")
            .digest(uri.toByteArray(Charsets.UTF_8)), android.util.Base64.NO_WRAP)
        if (!handoff.begin(id)) return handoff.active
        showExchange()
        accountLifecycle.execute {
            val outcome = runCatching {
                when (val r = signIn.complete(uri)) {
                    is SignIn.Result.SignedIn -> if (runCatching { tokens.signedIn(r.tokens) }.getOrDefault(false))
                        Outcome.SAVED else Outcome.SAVE_FAILED
                    is SignIn.Result.Refused -> if (r.error == "access_denied") Outcome.CANCELLED else Outcome.REFUSED
                    SignIn.Result.Unreachable -> Outcome.UNREACHABLE
                }
            }.getOrDefault(Outcome.UNREACHABLE)
            main.post { handoff.complete(outcome) }
        }
        return true
    }

    /**
     * Signed in: resume the running broadcast if this is its account, even when this screen is gone; with another
     * account, stay on sign-in (which says whose is needed).
     */
    private fun continueSignedIn() {
        val owner = LiveConnection.runningOwner
        val notify = shouldNotifyLiveResume(resume, owner, tokens.currentSubject)
        if (notify) LiveConnection.signedIn()
        if (!alive) return
        if (resume && !notify) signedOut(null) else afterSignIn()
    }

    private fun afterSignIn() {
        if (resume) {
            // Signed-in notification is delivered independently of this Activity's lifetime.
            finish(); return
        }
        loadEngines()
    }

    // ---- engines ------------------------------------------------------------------------------------------------

    private fun loadEngines() {
        body.removeAllViews(); header("Engines")
        body.addView(text("Loading…", 15f, MUTED))
        val mine = screen
        io {
            tokens.publishCachedChainSnapshot()
            val (a, owner) = tokens.owned()
            val result: Any = when {
                a !is ConnectedPublish.AccessResult.Token -> a
                // Stored before the account was recorded: only a new sign-in can say whose connections these are.
                owner == null -> ConnectedPublish.AccessResult.RefreshRefused
                else -> runCatching { api.engines(a.value) }.getOrElse { it }
            }
            tokens.refreshChainSnapshot()
            main.post { if (alive && mine == screen) showEngines(result, owner) }
        }
    }

    private fun showEngines(result: Any, owner: String?) {
        body.removeAllViews(); header("Engines")
        tokens.chain()?.text?.let { body.addView(text(it, 15f, WARN), lp(bottom = 8)) }
        @Suppress("UNCHECKED_CAST")
        when (result) {
            is List<*> -> {
                val engines = result as List<EngineEntry>
                if (engines.isEmpty()) body.addView(text("No engines yet. An engine your organisation adds appears here.", 15f, MUTED))
                else body.addView(text("Choose an engine to connect to.", 15f, MUTED), lp(bottom = 12))
                engines.forEach { body.addView(engineCard(it, checkNotNull(owner)), lp(bottom = 12)) }
            }
            ConnectedPublish.AccessResult.RefreshRefused -> return signedOut("Your sign-in ended. Sign in again.")
            else -> {
                body.addView(text("Could not load engines. Check the connection.", 15f, WARN))
                body.addView(button("Try again") { loadEngines() }, lp(top = 12))
            }
        }
        body.addView(button("Sign out") { signOut() }, lp(top = 24))
    }

    private fun engineCard(e: EngineEntry, owner: String): View {
        val c = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; background = card(); setPadding(dp(16), dp(14), dp(16), dp(14)) }
        c.addView(text(e.name, 19f, bold = true))
        val status = when {
            !e.online -> "Offline" + (e.lastSeenAtMs?.let { " · seen ${ago(it)}" } ?: "")
            !e.canConnect -> "Online · Needs operator role"
            else -> "Online"
        }
        c.addView(text(status, 15f, if (!e.canConnect && e.online) WARN else MUTED))
        if (e.online && e.canConnect) {
            c.isClickable = true; c.isFocusable = true
            c.contentDescription = "${e.name}, $status"
            c.setOnClickListener { chooseSend(e, owner) }
        }
        return c
    }

    private fun ago(ms: Long): String {
        val m = (System.currentTimeMillis() - ms) / 60_000
        return when { m < 1 -> "just now"; m < 60 -> "$m min ago"; m < 48 * 60 -> "${m / 60} h ago"; else -> "${m / 1440} d ago" }
    }

    // ---- choose what to send, connect ---------------------------------------------------------------------------

    private fun chooseSend(e: EngineEntry, owner: String) {
        body.removeAllViews(); header(e.name)
        if (e.publishObjects.isEmpty()) {
            body.addView(text("This engine has no phone source set up yet. Ask the operator to add one.", 15f, MUTED))
        }
        e.publishObjects.forEach { p ->
            body.addView(button("Publish as ${p.id}", primary = true) { connect(e, p, owner) }, lp(top = 12))
        }
        body.addView(button("Engines") { loadEngines() }, lp(top = 24))
    }

    private fun connect(e: EngineEntry, p: PublishObject, owner: String) {
        body.removeAllViews(); header(e.name)
        if (!LiveConnection.beginConnect(e.engineId, p.id)) {
            val note = if (LiveConnection.isRunningSource(e.engineId, p.id))
                "This source is in use. Stop the broadcast and any recording before you reconnect."
            else "A connection to this source is already in progress. Try again shortly."
            body.addView(text(note, 15f, WARN))
            body.addView(button("Engines") { loadEngines() }, lp(top = 12))
            return
        }
        body.addView(text("Connecting…", 15f, MUTED))
        val mine = screen
        io {
            val publish = runCatching {
                val id = InstallationId.get(File(noBackupFilesDir, "installation-id"))
                ConnectedPublish(api, { tokens.getFor(owner) }, e, p, id, onAccessRejected = tokens::rejectAccessToken,
                    owner = owner)
            }.getOrNull()
            val (outcome, person) = runCatching { publish?.open() }.getOrNull() ?: (RenewOutcome.BACKEND_UNREACHABLE to null)
            main.post {
                val opened = publish?.takeIf { it.canEnterLive(outcome, person) }
                val screenCurrent = alive && mine == screen
                LiveConnection.endConnect(e.engineId, p.id, opened, publish?.openResultUnknown == true, screenCurrent)
                if (!screenCurrent) {
                    if (opened != null) io { opened.discardUnclaimed() }
                    return@post
                }
                if (opened != null) {
                    startActivity(Intent(this, LiveActivity::class.java)
                        .putExtra(LiveActivity.EXTRA_ENGINE, e.engineId)
                        .putExtra(LiveActivity.EXTRA_OBJECT, p.id)
                        .putExtra(LiveActivity.EXTRA_DESTINATION, e.name))
                    finish()
                } else {
                    body.removeAllViews(); header(e.name)
                     body.addView(text(when {
                        publish == null -> "Could not prepare this device. Try again."
                        person != null -> "The studio needs a person: ${person.name.lowercase().replace('_', ' ')}."
                        outcome == RenewOutcome.REFRESH_REFUSED -> "Your sign-in ended. Sign in again."
                        else -> "Could not connect. Check the connection and try again."
                    }, 15f, WARN))
                    body.addView(button("Try again", primary = true) { connect(e, p, owner) }, lp(top = 12))
                    body.addView(button("Engines") { loadEngines() }, lp(top = 12))
                }
            }
        }
    }

    private fun signOut() {
        // A refresh can hold the shared account lock during HTTP. Never wait for it on the UI thread.
        body.removeAllViews()
        val account = tokens
        val mine = screen
        accountLifecycle.execute {
            val cleared = runCatching { account.signOut() }.getOrDefault(false)
            main.post {
                LiveConnection.current = null
                if (!alive || mine != screen) return@post
                if (cleared) signedOut(null) else retrySignOut()
            }
        }
    }

    private fun retrySignOut() {
        body.removeAllViews()
        body.addView(text("Could not clear this sign-in. Try again.", 15f, WARN))
        body.addView(button("Sign out") { signOut() }, lp(top = 24))
    }

    // ---- views ---------------------------------------------------------------------------------------------------

    private fun header(t: String) = body.addView(text(t, 28f, bold = true), lp(bottom = 8))

    private fun text(t: String, size: Float, color: Int = FG, bold: Boolean = false) = TextView(this).apply {
        text = t; setTextSize(TypedValue.COMPLEX_UNIT_SP, size); setTextColor(color)
        if (bold) setTypeface(Typeface.DEFAULT, Typeface.BOLD)
    }

    private fun button(label: String, primary: Boolean = false, onClick: () -> Unit) = Button(this).apply {
        text = label; isAllCaps = false; setTextSize(TypedValue.COMPLEX_UNIT_SP, 17f); setTextColor(FG)
        background = GradientDrawable().apply {
            setColor(if (primary) 0xff1d2a44.toInt() else 0xff10141c.toInt()); cornerRadius = dp(28).toFloat()
            setStroke(dp(2), if (primary) 0xff5b8def.toInt() else 0xff3a4252.toInt())
        }
        minHeight = dp(56); setOnClickListener { onClick() }
    }

    private fun card() = GradientDrawable().apply { setColor(0xff151a23.toInt()); cornerRadius = dp(16).toFloat(); setStroke(dp(1), 0xff2a3140.toInt()) }

    private fun lp(top: Int = 0, bottom: Int = 0) = LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply {
        topMargin = dp(top); bottomMargin = dp(bottom)
    }

    private val BG = 0xff0a0c10.toInt(); private val FG = 0xffedf1f7.toInt()
    private val MUTED = 0xffa9b2c3.toInt(); private val WARN = 0xffffc266.toInt()
}
