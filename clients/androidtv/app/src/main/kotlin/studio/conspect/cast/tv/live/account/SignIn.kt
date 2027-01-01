package studio.conspect.cast.tv.live.account

import org.json.JSONObject
import studio.conspect.cast.tv.live.session.EngineHttp
import java.io.File
import java.security.SecureRandom

/**
 * Interactive sign-in (#1070): Custom Tab + PKCE S256 against the registered public client `studio.conspect.cast.tv`
 * (web apps/auth migration 0006: one exact redirect `studio.conspect.cast.tv:/oauth2/callback`, scopes openid
 * offline_access account:fleet:read, no secret).
 *
 * The pending request (verifier + state) survives the app process dying while the browser is in front: it is kept in
 * no-backup storage for at most [PENDING_TTL_MS] and taken exactly once by the redirect. A redirect with no pending
 * request, a stale one or another state is refused; nothing is guessed.
 */
internal class SignIn(
    private val http: EngineHttp,
    private val pendingFile: File,
    private val nowMs: () -> Long = System::currentTimeMillis,
    private val tokenUrl: String = OAuthConfig.TOKEN,
) {
    companion object {
        const val PENDING_TTL_MS = 10 * 60_000L
        private val pendingLock = Any()
    }

    sealed class Result {
        data class SignedIn(val tokens: Tokens) : Result()
        /** The person cancelled or the server refused (error code only, never a URL). */
        data class Refused(val error: String) : Result()
        /** No network or 5xx: try again. */
        data object Unreachable : Result()
    }

    /** A new request: persisted, then its authorize URL for the Custom Tab. */
    fun begin(random: SecureRandom = SecureRandom()): String = synchronized(pendingLock) {
        val p = PkceRequest.create(random)
        val tmp = File(pendingFile.parentFile, pendingFile.name + ".tmp")
        tmp.writeText(JSONObject().put("v", p.verifier).put("s", p.state).put("at", nowMs()).toString())
        check(tmp.renameTo(pendingFile))
        p.authorizeUrl()
    }

    /** True when a redirect is the registered callback (anything else is not ours to handle). */
    fun isCallback(uri: String?): Boolean = uri != null && uri.startsWith(OAuthConfig.REDIRECT_URI + "?")

    /** Consume only a matching callback across Activity instances. Exchange outside the lock, off the main thread. */
    fun complete(redirect: String): Result {
        val (pending, code) = synchronized(pendingLock) {
            val request = readPending() ?: return Result.Refused("no_pending_request")
            val result = request.codeFrom(redirect)
            val error = result.exceptionOrNull()
            if (error != null && error !is OAuthError) return Result.Refused("invalid_redirect")
            if (!pendingFile.delete()) return Result.Refused("no_pending_request")
            if (error is OAuthError) return Result.Refused(error.code)
            request to result.getOrThrow()
        }
        val r = runCatching {
            http.call("POST", tokenUrl, null, pending.tokenForm(code), "application/x-www-form-urlencoded")
        }.getOrElse { return Result.Unreachable }
        if (r.status == 200 && r.body != null) {
            val t = runCatching { Tokens.fromTokenResponse(r.body, nowMs()) }.getOrElse { return Result.Refused("bad_token_response") }
            if (t.refresh == null) return Result.Refused("no_refresh_token")
            // Connections are bound to the account that made them; without `sub` there is nothing to bind to.
            val subject = IdToken.subject(r.body) ?: return Result.Refused("no_subject")
            // The chain deadline is the ID token's auth_time + 30 days (the server's anchor), not when the app got
            // the tokens. Missing or unreadable: the app's own time, the later and so the less safe guess is avoided
            // by never stating more days than the server could allow (now is ≥ auth_time).
            return Result.SignedIn(t.withSubject(subject).withFirstAuth(IdToken.authTimeMs(r.body) ?: nowMs()))
        }
        if (r.status == 0 || r.status >= 500) return Result.Unreachable
        val error = r.body?.let { runCatching { JSONObject(it).optString("error") }.getOrNull() }?.takeIf { it.isNotEmpty() }
        return Result.Refused(error ?: "http_${r.status}")
    }

    private fun readPending(): PkceRequest? {
        if (!pendingFile.isFile) return null
        val o = runCatching { JSONObject(pendingFile.readText()) }.getOrNull()
        if (o == null || nowMs() - o.optLong("at") !in 0..PENDING_TTL_MS) {
            pendingFile.delete()
            return null
        }
        val v = o.optString("v"); val s = o.optString("s")
        if (v.isEmpty() || s.isEmpty()) return null
        return PkceRequest(v, PkceRequest.challenge(v), s)
    }
}

/**
 * Claims of the token response's ID token: `auth_time` for the in-app deadline, `sub` to keep a connection with the
 * account that made it. The token arrived over TLS straight from the token endpoint (OIDC Core 3.1.3.7 allows that
 * without a signature check). The app grants nothing on these claims; the server authorises every call.
 */
internal object IdToken {
    fun authTimeMs(tokenResponse: String): Long? =
        claims(tokenResponse)?.optLong("auth_time", -1)?.takeIf { it > 0 }?.times(1000)

    fun subject(tokenResponse: String): String? {
        val payload = claims(tokenResponse) ?: return null
        // The issuer is the origin, not the /api/auth path. Compare literally, without URL normalisation.
        if (payload.opt("iss") != OAuthConfig.AUTH_BASE) return null
        // The native client expects one audience. Do not bind a broadcast to another client's identity.
        val audience = payload.opt("aud")
        val single = if (audience is org.json.JSONArray) audience.takeIf { it.length() == 1 }?.opt(0) else audience
        if (single != OAuthConfig.CLIENT_ID) return null
        if (payload.has("azp") && payload.opt("azp") != OAuthConfig.CLIENT_ID) return null
        return (payload.opt("sub") as? String)?.takeIf { it.isNotBlank() }
    }

    private fun claims(tokenResponse: String): JSONObject? = runCatching {
        val jwt = JSONObject(tokenResponse).optString("id_token").takeIf { it.count { c -> c == '.' } == 2 } ?: return null
        val payload = jwt.split('.')[1]
        JSONObject(String(Base64Url.decode(payload), Charsets.UTF_8)) // java.util.Base64 is API 26; minSdk 24
    }.getOrNull()
}

/** This app installation's id for connect grants (a random UUID v4, kept in no-backup storage, never transferred). */
internal object InstallationId {
    fun get(file: File, random: SecureRandom = SecureRandom()): String {
        val re = Regex("[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}")
        runCatching { file.readText().trim() }.getOrNull()?.takeIf { re.matches(it) }?.let { return it }
        val b = ByteArray(16).also(random::nextBytes)
        b[6] = ((b[6].toInt() and 0x0f) or 0x40).toByte()
        b[8] = ((b[8].toInt() and 0x3f) or 0x80).toByte()
        val h = b.joinToString("") { "%02x".format(it) }
        val id = "${h.substring(0, 8)}-${h.substring(8, 12)}-${h.substring(12, 16)}-${h.substring(16, 20)}-${h.substring(20)}"
        file.writeText(id)
        return id
    }
}
