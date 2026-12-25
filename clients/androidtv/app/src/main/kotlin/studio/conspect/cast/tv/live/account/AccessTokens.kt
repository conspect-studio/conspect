package studio.conspect.cast.tv.live.account

import org.json.JSONObject
import studio.conspect.cast.tv.live.session.EngineHttp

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
 * - A lost response (the server may have rotated, we never saw it): Unreachable, the stored token is untouched and
 *   tried again. If the server already retired it, that retry is invalid_grant → sign in again; avoiding that needs a
 *   reuse grace window on the auth server (noted on #1070), not something the client can repair.
 * One refresh at a time across the screen and the service: they share [shared] (one process; the :watchdog process
 * never refreshes). Thread-safe.
 */
internal class AccessTokens(
    private val http: EngineHttp,
    private val store: TokenStore,
    private val nowMs: () -> Long = System::currentTimeMillis,
    private val tokenUrl: String = OAuthConfig.TOKEN,
) {
    @Volatile private var cached: Tokens? = null

    /** After an interactive sign-in. */
    @Synchronized fun signedIn(t: Tokens) { cached = t; unsaved = true; saveIfNeeded() }

    /** Tests: a session whose store write already failed. */
    @Synchronized internal fun signedInWithoutStore(t: Tokens) { cached = t }

    /** A rotated refresh token not yet on disk. */
    private var unsaved = false

    private fun saveIfNeeded() {
        val t = cached ?: return
        if (unsaved && runCatching { store.save(t) }.isSuccess) unsaved = false
    }

    @Synchronized fun get(): ConnectedPublish.AccessResult {
        saveIfNeeded()
        cached?.takeIf { it.accessValid(nowMs()) }?.let { return ConnectedPublish.AccessResult.Token(it.access) }
        val refresh = cached?.refresh ?: store.loadRefresh() ?: return ConnectedPublish.AccessResult.RefreshRefused
        val r = runCatching {
            http.call("POST", tokenUrl, null, refreshForm(refresh), "application/x-www-form-urlencoded")
        }.getOrElse { return ConnectedPublish.AccessResult.Unreachable }
        if (r.status == 200 && r.body != null) {
            val t = runCatching { Tokens.fromTokenResponse(r.body, nowMs(), refresh) }
                .getOrElse { return ConnectedPublish.AccessResult.Unreachable }
            cached = t
            unsaved = t.refresh != refresh
            saveIfNeeded()
            return ConnectedPublish.AccessResult.Token(t.access)
        }
        val error = r.body?.let { runCatching { JSONObject(it).optString("error") }.getOrNull() }
        return if ((r.status == 400 || r.status == 401) && error == "invalid_grant") {
            cached = null
            ConnectedPublish.AccessResult.RefreshRefused
        } else ConnectedPublish.AccessResult.Unreachable
    }
}

/** The process's one [AccessTokens] (screen and service share it, so only one refresh runs at a time). */
internal object AccountSession {
    @Volatile private var instance: AccessTokens? = null
    @Synchronized fun shared(make: () -> AccessTokens): AccessTokens = instance ?: make().also { instance = it }
}
