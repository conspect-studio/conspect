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
 * Thread-safe; one refresh at a time.
 */
internal class AccessTokens(
    private val http: EngineHttp,
    private val store: TokenStore,
    private val nowMs: () -> Long = System::currentTimeMillis,
    private val tokenUrl: String = OAuthConfig.TOKEN,
) {
    @Volatile private var cached: Tokens? = null

    /** After an interactive sign-in. */
    @Synchronized fun signedIn(t: Tokens) { cached = t; store.save(t) }

    @Synchronized fun get(): ConnectedPublish.AccessResult {
        cached?.takeIf { it.accessValid(nowMs()) }?.let { return ConnectedPublish.AccessResult.Token(it.access) }
        val refresh = cached?.refresh ?: store.loadRefresh() ?: return ConnectedPublish.AccessResult.RefreshRefused
        val r = runCatching {
            http.call("POST", tokenUrl, null, refreshForm(refresh), "application/x-www-form-urlencoded")
        }.getOrElse { return ConnectedPublish.AccessResult.Unreachable }
        if (r.status == 200 && r.body != null) {
            val t = runCatching { Tokens.fromTokenResponse(r.body, nowMs(), refresh) }
                .getOrElse { return ConnectedPublish.AccessResult.Unreachable }
            cached = t
            if (t.refresh != refresh) store.save(t)
            return ConnectedPublish.AccessResult.Token(t.access)
        }
        val error = r.body?.let { runCatching { JSONObject(it).optString("error") }.getOrNull() }
        return if ((r.status == 400 || r.status == 401) && error == "invalid_grant") {
            cached = null
            ConnectedPublish.AccessResult.RefreshRefused
        } else ConnectedPublish.AccessResult.Unreachable
    }
}
