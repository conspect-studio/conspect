package studio.conspect.cast.tv.live.account

import org.json.JSONObject
import studio.conspect.cast.tv.live.session.EngineHttp
import java.security.SecureRandom

/**
 * The account's access token for background work (#1070): a session renewal after an hour offline, an engine restart,
 * or any SESSION hold runs with no person present, so an expired access token is refreshed here with the stored
 * refresh token, never by asking the user.
 *
 * - A valid cached token is returned as is (60 s skew).
 * - Expired: one refresh_token grant. A rotated refresh token is stored; a missing one keeps the old.
 * - invalid_grant (400/401 with that error): [ConnectedPublish.AccessResult.RefreshRefused]. Only a notice ("Sign in
 *   again"); the supervisor keeps retrying the engine and nothing sending stops.
 * - Network or 5xx: Unreachable; the supervisor backs off and asks again.
 * - Signed out (no refresh token): RefreshRefused.
 * - Rotation: the new refresh token is written to the store BEFORE the new access token is used or returned, so a
 *   process death right after the response cannot leave only a dead token on disk. If the write fails the token is
 *   kept in memory and the write is retried on the next call.
 * - Persist the retry ID with the refresh token before sending the request. After a lost reply, send the same pair
 *   even after process restart (web #884). A successor must not be used to refresh until it is stored.
 * One refresh at a time across the screen and the service: they share [shared] (one process; the :watchdog process
 * never refreshes). Thread-safe.
 */
internal class AccessTokens(
    private val http: EngineHttp,
    private val store: TokenStore,
    private val nowMs: () -> Long = System::currentTimeMillis,
    private val tokenUrl: String = OAuthConfig.TOKEN,
    private val revokeUrl: String = OAuthConfig.REVOKE,
) {
    @Volatile private var cached: Tokens? = null
    @Volatile private var chainFirstAuthMs: Long? = null
    /** The signed-in account's OIDC `sub`, readable without the lock; null when signed out or not yet loaded. */
    @Volatile var currentSubject: String? = null
        private set
    private val random = SecureRandom()

    /**
     * After an interactive sign-in: a new chain. Switch to the new tokens, store them, and only then revoke the old
     * refresh token — best effort and exactly once, never retried: until web#882 ships, revoking an already revoked
     * token signs the person out of the whole family. Not revoked when the new ones could not be stored (the old
     * one may still be the only token on disk). Network: call off the main thread.
     */
    @Synchronized fun signedIn(t: Tokens): Boolean {
        val old = cached?.refresh ?: store.loadRefresh()
        val next = t.withFirstAuth(t.firstAuthMs ?: nowMs()).withRefreshRetryId(null)
        // An interactive account switch must not leave memory and disk on different accounts.
        if (runCatching { store.save(next) }.isFailure) return false
        locallySignedOut = false
        signOutIncomplete = false
        cached = next
        currentSubject = next.subject
        unsaved = false
        updateChainSnapshot()
        if (old != null && old != t.refresh) {
            runCatching { http.call("POST", revokeUrl, null, revokeForm(old), "application/x-www-form-urlencoded") }
        }
        return true
    }

    private var locallySignedOut = false
    private var signOutIncomplete = false

    /** null means local deletion needs a retry. Call off the main thread. */
    @Synchronized fun startupAccess(): ConnectedPublish.AccessResult? =
        if (signOutIncomplete) null else get()

    /** Local sign-out serializes with refresh. Do not revoke a grant or stop a running broadcast here. */
    @Synchronized fun signOut(): Boolean {
        locallySignedOut = true
        cached = null
        currentSubject = null
        chainFirstAuthMs = null
        unsaved = false
        signOutIncomplete = true
        val cleared = store.clear()
        signOutIncomplete = !cleared
        return cleared
    }

    /** Days left before the server refuses this sign-in chain, for the in-app warning; null when signed out. */
    /** Non-blocking UI read; populated by lifecycle/account work and never consults disk here. */
    fun chain(): ChainAge.Status? = chainFirstAuthMs?.let { ChainAge.status(it, nowMs()) }

    /** Load first-auth metadata from storage away from UI callers. */
    @Synchronized fun refreshChainSnapshot() { updateChainSnapshot() }

    /** Publish the locally-known first-auth metadata before starting potentially slow account I/O. */
    @Synchronized fun publishCachedChainSnapshot() {
        chainFirstAuthMs = if (locallySignedOut) null else cached?.firstAuthMs
    }

    private fun updateChainSnapshot() {
        chainFirstAuthMs = if (locallySignedOut) null else cached?.firstAuthMs ?: store.loadFirstAuthMs()
    }

    /** Tests: a session whose store write already failed. */
    @Synchronized internal fun signedInWithoutStore(t: Tokens) { cached = t }

    /** Invalidate a backend-rejected cached access token without disturbing a concurrent rotation/sign-in. */
    @Synchronized fun rejectAccessToken(rejected: String) {
        val current = cached
        if (current?.access == rejected) cached = Tokens("", 0, current.refresh, current.subject,
            current.firstAuthMs, current.refreshRetryId)
    }

    /** A rotated refresh token not yet on disk. */
    private var unsaved = false

    private fun saveIfNeeded() {
        val t = cached ?: return
        if (unsaved && runCatching { store.save(t) }.isSuccess) unsaved = false
    }

    /**
     * The access token and the account it belongs to, taken under one lock: what a new connection is bound to. A
     * sign-in cannot come between the two.
     */
    @Synchronized fun owned(): Pair<ConnectedPublish.AccessResult, String?> = get() to currentSubject

    /**
     * The access token of [owner] only. Another account, a stored sign-in without a subject, or none at all is
     * [ConnectedPublish.AccessResult.RefreshRefused] with no write and no request: a connection made by one account
     * never renews or opens a Return with another's token. [owner] signing in again is served as before.
     */
    @Synchronized fun getFor(owner: String): ConnectedPublish.AccessResult {
        val held = cached ?: if (locallySignedOut) null else store.loadRefreshState()
        return if (held?.subject != owner) ConnectedPublish.AccessResult.RefreshRefused else get()
    }

    /**
     * The access token, refreshed only now that it is needed (no timer refreshes). [linkBad]: the network is known to
     * be failing; a token that still works (inside the 60 s early-refresh skew but not expired) is used as is rather
     * than start a refresh on an unreliable link.
     */
    @Synchronized fun get(linkBad: Boolean = false): ConnectedPublish.AccessResult {
        if (locallySignedOut) return ConnectedPublish.AccessResult.RefreshRefused
        val held = cached ?: store.loadRefreshState()
        currentSubject = held?.subject
        saveIfNeeded()
        // A usable access token in memory does not prove its successor refresh token reached disk.
        if (unsaved) return ConnectedPublish.AccessResult.Unreachable
        cached?.takeIf { it.accessValid(nowMs()) || (linkBad && it.accessValid(nowMs(), skewMs = 0)) }
            ?.let { return ConnectedPublish.AccessResult.Token(it.access) }
        val current = held ?: return ConnectedPublish.AccessResult.RefreshRefused
        val refresh = current.refresh ?: return ConnectedPublish.AccessResult.RefreshRefused
        val retryId = current.refreshRetryId ?: Base64Url.encodeToString(ByteArray(16).also(random::nextBytes)).also { id ->
            cached = current.withRefreshRetryId(id)
            unsaved = true
            saveIfNeeded()
            if (unsaved) return ConnectedPublish.AccessResult.Unreachable
        }
        val r = runCatching {
            http.call("POST", tokenUrl, null, refreshForm(refresh, retryId), "application/x-www-form-urlencoded")
        }.getOrElse { return ConnectedPublish.AccessResult.Unreachable }
        if (r.status == 200 && r.body != null) {
            val first = current.firstAuthMs
            val t = runCatching {
                Tokens.fromTokenResponse(r.body, nowMs(), refresh).withFirstAuth(first).withSubject(current.subject)
            }
                .getOrElse { return ConnectedPublish.AccessResult.Unreachable }
            cached = t
            unsaved = true
            saveIfNeeded()
            if (unsaved) return ConnectedPublish.AccessResult.Unreachable
            return ConnectedPublish.AccessResult.Token(t.access)
        }
        val error = r.body?.let { runCatching { JSONObject(it).optString("error") }.getOrNull() }
        return if ((r.status == 400 || r.status == 401) && error == "invalid_grant") {
            cached = null
            currentSubject = null
            store.clear()
            chainFirstAuthMs = null
            ConnectedPublish.AccessResult.RefreshRefused
        } else ConnectedPublish.AccessResult.Unreachable
    }
}

/** The process's one [AccessTokens] (screen and service share it, so only one refresh runs at a time). */
internal object AccountSession {
    @Volatile private var instance: AccessTokens? = null
    @Synchronized fun shared(make: () -> AccessTokens): AccessTokens = instance ?: make().also { instance = it }
}

/**
 * The server ends a sign-in chain 30 days after its first authentication. The app warns in the last [WARN_DAYS] days
 * and at Go live when [NEAR_DAYS] or fewer remain; it never stops a running broadcast for it (a refused refresh after
 * that is the ordinary sign-in alert).
 */
internal object ChainAge {
    const val LIMIT_DAYS = 30L; const val WARN_DAYS = 5L; const val NEAR_DAYS = 2L
    private const val DAY = 86_400_000L

    data class Status(val daysLeft: Long, val warn: Boolean, val nearForGoLive: Boolean) {
        /** The in-app line, or null when there is nothing to say. */
        val text: String? get() = when {
            daysLeft <= 0 -> "Sign in again to keep connecting to the studio."
            warn -> "Sign in again within ${daysLeft} day${if (daysLeft == 1L) "" else "s"} to keep connecting to the studio."
            else -> null
        }
    }

    fun status(firstAuthMs: Long, nowMs: Long): Status {
        val left = ((firstAuthMs + LIMIT_DAYS * DAY) - nowMs).let { if (it <= 0) 0 else (it + DAY - 1) / DAY }
        return Status(left, left <= WARN_DAYS, left <= NEAR_DAYS)
    }
}
