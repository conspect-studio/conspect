package studio.conspect.cast.tv.live.session

import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL

/**
 * Secrets that must never reach a log, an exception message shown in UI, or a crash report: tickets and tokens in
 * URLs, bearer credentials, engine session tokens (`ces1.`), account grants (`cgr1.`) and JWTs.
 */
internal object Redact {
    private val patterns = listOf(
        Regex("""(?i)([?&#](?:ticket|token|access_token|refresh_token|code|jwt|key)=)[^&#\s"']*"""),
        Regex("""(?i)(bearer\s+)\S+"""),
        Regex("""\b(ces1|cgr1)\.[A-Za-z0-9._~+/=-]+"""),
        Regex("""\beyJ[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]*"""),
    )

    fun text(s: String?): String {
        if (s == null) return ""
        var out: String = s
        for ((i, p) in patterns.withIndex()) {
            out = p.replace(out) { m -> if (i >= 2) "<redacted>" else m.groupValues[1] + "<redacted>" }
        }
        return out.take(300)
    }

    /** Scheme, host and port only: what may appear in diagnostics. */
    fun origin(url: String): String = runCatching {
        val u = URL(url); u.protocol + "://" + u.host + (if (u.port >= 0) ":${u.port}" else "")
    }.getOrDefault("<invalid url>")
}

/** One HTTP answer. [problemType] is the RFC 9457 `type` when the body was problem+json. */
internal class EngineResponse(val status: Int, val body: String?, val problemType: String?,
    /** Raw Retry-After header (429/503). */
    val retryAfter: String? = null) {
    val ok: Boolean get() = status in 200..299
    fun failure(): LegFailure = LegFailure.fromHttp(status, problemType, TransportPolicy.retryAfterMs(retryAfter))
    fun json(): JSONObject = JSONObject(checkNotNull(body) { "empty body" })
    override fun toString() = "EngineResponse(status=$status, problem=${problemType ?: "-"})"
}

/** Engine and backend calls with a bearer credential in the Authorization header, never in the URL. */
internal interface EngineHttp {
    fun call(method: String, url: String, bearer: String?, body: String? = null,
        contentType: String = "application/json"): EngineResponse
}

/** Production: the platform trust store, nothing else. */
internal object UrlEngineHttp : EngineHttp by HttpsEngineHttp(null)

/**
 * [tls] replaces the trust decision for one client. Only instrumentation tests pass one (a pinned self-signed test
 * receiver); app code always uses [UrlEngineHttp]. Hostname verification is left to the platform either way.
 */
internal class HttpsEngineHttp(private val tls: javax.net.ssl.SSLSocketFactory?) : EngineHttp {
    private companion object {
        const val TIMEOUT_MS = 8_000
        const val MAX_BODY = 256 * 1024
    }

    override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
        // Cleartext is refused by the manifest; refuse it here too so a typo can never send a credential in clear.
        require(url.startsWith("https://")) { "https required" }
        val conn = URL(url).openConnection() as HttpURLConnection
        if (tls != null) (conn as javax.net.ssl.HttpsURLConnection).sslSocketFactory = tls
        try {
            conn.connectTimeout = TIMEOUT_MS
            conn.readTimeout = TIMEOUT_MS
            conn.instanceFollowRedirects = false // a redirect would carry the Authorization header elsewhere
            conn.useCaches = false
            conn.requestMethod = method
            conn.setRequestProperty("User-Agent", "Conspect-Android")
            conn.setRequestProperty("Accept", "application/json, application/problem+json")
            if (bearer != null) conn.setRequestProperty("Authorization", "Bearer $bearer")
            if (body != null) {
                conn.doOutput = true
                conn.setRequestProperty("Content-Type", contentType)
                conn.outputStream.use { it.write(body.toByteArray(Charsets.UTF_8)) }
            }
            val status = conn.responseCode
            val stream = if (status >= 400) conn.errorStream else conn.inputStream
            val text = stream?.use { input ->
                val buf = java.io.ByteArrayOutputStream()
                val chunk = ByteArray(8192)
                while (true) {
                    val n = input.read(chunk); if (n < 0) break
                    buf.write(chunk, 0, n)
                    check(buf.size() <= MAX_BODY) { "response too large" }
                }
                buf.toString("UTF-8")
            }
            val problem = if (conn.contentType?.startsWith("application/problem+json") == true && text != null)
                runCatching { JSONObject(text).optString("type").takeIf { it.isNotEmpty() } }.getOrNull() else null
            return EngineResponse(status, text, problem, conn.getHeaderField("Retry-After"))
        } catch (e: java.io.IOException) {
            return EngineResponse(0, null, null)
        } finally {
            conn.disconnect()
        }
    }
}
