package studio.conspect.cast.tv.live.account

import java.net.URLEncoder
import java.security.MessageDigest
import java.security.SecureRandom

/**
 * OAuth 2.1 authorization code + PKCE S256 for the public client `studio.conspect.cast.tv` (connect contract §1).
 * The authorize URL opens in a Custom Tab (never a WebView); the redirect comes back through the private-use scheme.
 */
internal object OAuthConfig {
    const val CLIENT_ID = "studio.conspect.cast.tv"
    const val REDIRECT_URI = "studio.conspect.cast.tv:/oauth2/callback"
    const val SCOPE = "openid offline_access account:fleet:read"
    const val AUTH_BASE = "https://auth.conspect.studio"
    const val API_BASE = "https://api.conspect.studio/v0"
    const val AUTHORIZE = "$AUTH_BASE/api/auth/oauth2/authorize"
    const val TOKEN = "$AUTH_BASE/api/auth/oauth2/token"
    const val REVOKE = "$AUTH_BASE/api/auth/oauth2/revoke"
}

internal class PkceRequest(val verifier: String, val challenge: String, val state: String) {
    companion object {
        private val b64 = Base64Url

        /** RFC 7636: a 43..128 char verifier from 32 random bytes; S256 challenge; a separate random state. */
        fun create(random: SecureRandom = SecureRandom()): PkceRequest {
            val v = ByteArray(32).also(random::nextBytes)
            val s = ByteArray(16).also(random::nextBytes)
            val verifier = b64.encodeToString(v)
            return PkceRequest(verifier, challenge(verifier), b64.encodeToString(s))
        }

        fun challenge(verifier: String): String {
            require(verifier.length in 43..128 && verifier.all { it.isLetterOrDigit() || it in "-._~" }) { "bad verifier" }
            return b64.encodeToString(MessageDigest.getInstance("SHA-256").digest(verifier.toByteArray(Charsets.US_ASCII)))
        }
    }

    fun authorizeUrl(base: String = OAuthConfig.AUTHORIZE): String = base + "?" + form(
        "response_type" to "code", "client_id" to OAuthConfig.CLIENT_ID, "redirect_uri" to OAuthConfig.REDIRECT_URI,
        "scope" to OAuthConfig.SCOPE, "state" to state, "code_challenge" to challenge, "code_challenge_method" to "S256",
        // A fresh authentication, never a silently reused browser session: the server's 30-day chain limit counts
        // from the browser session's auth_time, so reuse could leave far less than 30 days.
        "prompt" to "login",
    )

    /**
     * Validates the redirect and returns the code. The redirect must match exactly (scheme, path), carry our state
     * once, and carry no error. A mismatched state is a forged or stale response and is refused.
     */
    fun codeFrom(redirect: String): Result<String> = runCatching {
        val q = redirect.indexOf('?')
        require(q > 0 && redirect.substring(0, q) == OAuthConfig.REDIRECT_URI) { "unexpected redirect" }
        val frag = redirect.indexOf('#').let { if (it < 0) redirect.length else it }
        val params = parseForm(redirect.substring(q + 1, frag))
        params["error"]?.let { throw OAuthError(it.single()) }
        require(params["state"] == listOf(state)) { "state mismatch" }
        val code = params["code"]?.singleOrNull()
        require(!code.isNullOrEmpty()) { "missing code" }
        code
    }

    fun tokenForm(code: String): String = form("grant_type" to "authorization_code", "code" to code,
        "redirect_uri" to OAuthConfig.REDIRECT_URI, "client_id" to OAuthConfig.CLIENT_ID, "code_verifier" to verifier)
}

internal class OAuthError(val code: String) : Exception("authorization refused: $code")

internal fun refreshForm(refresh: String, retryId: String? = null): String {
    val fields = mutableListOf("grant_type" to "refresh_token", "refresh_token" to refresh, "client_id" to OAuthConfig.CLIENT_ID)
    if (retryId != null) fields += "refresh_retry_id" to retryId
    return form(*fields.toTypedArray())
}

internal fun revokeForm(token: String) = form("token" to token, "client_id" to OAuthConfig.CLIENT_ID)

internal fun form(vararg pairs: Pair<String, String>): String =
    pairs.joinToString("&") { (k, v) -> enc(k) + "=" + enc(v) }

private fun enc(s: String) = URLEncoder.encode(s, "UTF-8").replace("+", "%20")

internal fun parseForm(q: String): Map<String, List<String>> = q.split('&').filter { it.isNotEmpty() }.map {
    val i = it.indexOf('=')
    val k = if (i < 0) it else it.substring(0, i)
    val v = if (i < 0) "" else it.substring(i + 1)
    java.net.URLDecoder.decode(k, "UTF-8") to java.net.URLDecoder.decode(v, "UTF-8")
}.groupBy({ it.first }, { it.second })

/** RFC 4648 section 5 base64url without padding. java.util.Base64 needs API 26; minSdk is 24. */
internal object Base64Url {
    private const val ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
    fun encodeToString(b: ByteArray): String {
        val out = StringBuilder((b.size * 4 + 2) / 3)
        var i = 0
        while (i + 2 < b.size) {
            val n = (b[i].toInt() and 0xff shl 16) or (b[i + 1].toInt() and 0xff shl 8) or (b[i + 2].toInt() and 0xff)
            out.append(ALPHABET[n ushr 18]).append(ALPHABET[n ushr 12 and 63]).append(ALPHABET[n ushr 6 and 63]).append(ALPHABET[n and 63])
            i += 3
        }
        when (b.size - i) {
            1 -> { val n = b[i].toInt() and 0xff shl 16; out.append(ALPHABET[n ushr 18]).append(ALPHABET[n ushr 12 and 63]) }
            2 -> {
                val n = (b[i].toInt() and 0xff shl 16) or (b[i + 1].toInt() and 0xff shl 8)
                out.append(ALPHABET[n ushr 18]).append(ALPHABET[n ushr 12 and 63]).append(ALPHABET[n ushr 6 and 63])
            }
        }
        return out.toString()
    }

    /** Decodes base64url with or without padding (the inverse of [encodeToString]). Throws on a foreign character. */
    fun decode(s: String): ByteArray {
        val body = s.trimEnd('=')
        val out = java.io.ByteArrayOutputStream(body.length * 3 / 4)
        var acc = 0; var bits = 0
        for (c in body) {
            val v = ALPHABET.indexOf(c)
            require(v >= 0) { "not base64url" }
            acc = (acc shl 6) or v; bits += 6
            if (bits >= 8) { bits -= 8; out.write(acc ushr bits and 0xff) }
        }
        return out.toByteArray()
    }
}
