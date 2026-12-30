package studio.conspect.cast.tv.live.account

import org.json.JSONArray
import org.json.JSONObject
import studio.conspect.cast.tv.live.session.EngineHttp
import studio.conspect.cast.tv.live.session.LegFailure

/** Connect contract draft 2.1 section 2: one engine the signed-in user may see. */
internal data class EngineEntry(
    val engineId: String,
    val orgId: String,
    val name: String,
    val online: Boolean,
    val lastSeenAtMs: Long?,
    val canConnect: Boolean,
    val publishObjects: List<PublishObject>,
    val returnOutputs: List<ReturnOutput>,
) {
    /** The return whose audio leaves out [objectId] (mix-minus). Never the full programme by default. */
    fun returnFor(objectId: String): ReturnOutput? = returnOutputs.firstOrNull { objectId in it.excludes }
}

internal data class PublishObject(val id: String, val camera: Boolean, val mic: Boolean)
internal data class ReturnOutput(val id: String, val excludes: List<String>)

internal enum class Operation(val wire: String) { PUBLISH_CAMERA("publish_camera"), PUBLISH_MIC("publish_mic"), PLAY_RETURN("play_return") }

/** One attachment in preference order (MoQ first). */
internal sealed class Attachment {
    data class Moq(val exchangeUrl: String, val broadcast: String) : Attachment()
    data class WebRtc(val kind: String, val signalUrl: String, val iceServers: String) : Attachment()
}

/** `POST /v0/engines/{id}/connect` 201. [credential] is single use; [toString] never prints it. */
internal class ConnectGrant(
    val grantId: String,
    val credential: String,
    val redeemByMs: Long?,
    val sessionEndsAtMs: Long?,
    val engineBaseUrl: String,
    val openSessionUrl: String,
    val excludes: List<String>?,
    val attachments: List<Attachment>,
) {
    override fun toString() = "ConnectGrant(grant=$grantId, engine=$engineBaseUrl, attachments=${attachments.size})"
}

/** `POST ENGINE/api/v1/account/sessions` 201. Token lives in memory only. */
internal class EngineSession(
    val sessionId: String,
    val token: String,
    val objectId: String,
    val operations: List<String>,
    val endsAtMs: Long?,
    val excludes: List<String>?,
) {
    override fun toString() = "EngineSession(id=$sessionId, object=$objectId, ops=$operations)"
}

internal class AccountRefused(val status: Int, val problem: String?) : Exception("account call refused: $status ${problem ?: ""}") {
    val failure: LegFailure get() = LegFailure.fromHttp(status, problem)
}

internal object EngineJson {
    fun engines(json: String): List<EngineEntry> {
        val arr = JSONObject(json).getJSONArray("engines")
        return (0 until arr.length()).map { i ->
            val o = arr.getJSONObject(i)
            EngineEntry(
                o.getString("engineId"), o.getString("orgId"), o.optString("name", o.getString("engineId")),
                o.optBoolean("online"), if (o.isNull("lastSeenAtMs")) null else o.optLong("lastSeenAtMs"),
                o.optBoolean("canConnect"),
                objects(o.optJSONArray("publishObjects")) { p ->
                    val kinds = strings(p.optJSONArray("kinds"))
                    PublishObject(p.getString("id"), "camera" in kinds, "mic" in kinds)
                },
                objects(o.optJSONArray("returnOutputs")) { r -> ReturnOutput(r.getString("id"), strings(r.optJSONArray("excludes"))) },
            )
        }
    }

    fun connectBody(orgId: String, installationId: String, objectId: String, ops: Set<Operation>, sessionHours: Int,
        publishingObjectId: String? = null, programmeAudio: Boolean = false): String {
        require(ops.isNotEmpty())
        require(Operation.PLAY_RETURN !in ops || ops.size == 1) { "play_return goes alone" }
        require(sessionHours in 1..12)
        require(Regex("[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}").matches(installationId))
        return JSONObject().apply {
            put("orgId", orgId); put("installationId", installationId); put("objectId", objectId)
            put("operations", JSONArray(ops.sortedBy { it.ordinal }.map { it.wire }))
            put("sessionHours", sessionHours)
            if (publishingObjectId != null) put("publishingObjectId", publishingObjectId)
            if (programmeAudio) put("programmeAudio", true)
        }.toString()
    }

    fun grant(json: String): ConnectGrant {
        val o = JSONObject(json)
        val engine = o.getJSONObject("engine")
        val base = engine.getString("baseUrl")
        val open = engine.getString("openSession")
        require(base.startsWith("https://") && open.startsWith("$base/")) { "engine URLs must be https and on the engine" }
        val atts = objects(o.optJSONArray("attachments")) { a ->
            when (a.optString("transport")) {
                "moq" -> a.getJSONObject("exchange").getString("url").takeIf { it.startsWith("$base/") }
                    ?.let { Attachment.Moq(it, a.getString("broadcast")) }
                "webrtc" -> a.getJSONObject("signal").let { s ->
                    s.getString("url").takeIf { it.startsWith("$base/") }
                        ?.let { Attachment.WebRtc(s.getString("kind"), it, a.optJSONArray("iceServers")?.toString() ?: "[]") }
                }
                else -> null // unknown transports are skipped, order kept
            }
        }.filterNotNull()
        return ConnectGrant(o.getString("grantId"), o.getString("credential"), time(o, "redeemBy"), time(o, "sessionEndsAt"),
            base, open, if (o.isNull("excludes")) null else strings(o.optJSONArray("excludes")), atts)
    }

    fun session(json: String): EngineSession {
        val o = JSONObject(json)
        val token = o.getString("sessionToken")
        require(token.startsWith("ces1.")) { "unexpected session token form" }
        return EngineSession(o.getString("sessionId"), token, o.getString("objectId"), strings(o.optJSONArray("operations")),
            time(o, "endsAt"), if (o.isNull("excludes")) null else strings(o.optJSONArray("excludes")))
    }

    private fun time(o: JSONObject, key: String): Long? =
        if (!o.has(key) || o.isNull(key)) null else rfc3339Ms(o.getString(key))

    private fun strings(a: JSONArray?): List<String> = if (a == null) emptyList() else (0 until a.length()).map { a.getString(it) }
    private fun <T> objects(a: JSONArray?, f: (JSONObject) -> T): List<T> =
        if (a == null) emptyList() else (0 until a.length()).map { f(a.getJSONObject(it)) }
}

/** Backend calls with the OAuth access token; engine session open with the single-use grant. */
internal class AccountApi(private val http: EngineHttp, private val apiBase: String = OAuthConfig.API_BASE) {
    init { require(apiBase.startsWith("https://")) }

    fun engines(access: String): List<EngineEntry> {
        val r = http.call("GET", "$apiBase/users/me/engines", access)
        if (r.status != 200) throw AccountRefused(r.status, r.problemType)
        return EngineJson.engines(checkNotNull(r.body))
    }

    fun connect(access: String, engineId: String, body: String): ConnectGrant {
        val r = http.call("POST", "$apiBase/engines/${enc(engineId)}/connect", access, body)
        if (r.status != 201) throw AccountRefused(r.status, r.problemType)
        return EngineJson.grant(checkNotNull(r.body))
    }

    /** Redeems the grant exactly once. The grant must not be reused, whatever the outcome. */
    fun openSession(grant: ConnectGrant): EngineSession {
        val r = http.call("POST", grant.openSessionUrl, grant.credential)
        if (r.status != 201) throw AccountRefused(r.status, r.problemType)
        return EngineJson.session(checkNotNull(r.body))
    }

    fun closeSession(grant: ConnectGrant, session: EngineSession) {
        closeSession(grant.engineBaseUrl, session)
    }

    fun closeSession(engineBaseUrl: String, session: EngineSession) {
        http.call("DELETE", "$engineBaseUrl/api/v1/account/sessions/${enc(session.sessionId)}", session.token)
    }

    fun revokeGrant(access: String, engineId: String, grantId: String) {
        val r = http.call("DELETE", "$apiBase/engines/${enc(engineId)}/grants/${enc(grantId)}", access)
        if (r.status != 204) throw AccountRefused(r.status, r.problemType)
    }

    private fun enc(s: String) = java.net.URLEncoder.encode(s, "UTF-8").replace("+", "%20")
}

/**
 * RFC 3339 UTC or offset timestamp to epoch ms (java.time needs API 26; minSdk is 24). Null when malformed.
 * Accepts `2026-12-24T07:30:00Z`, fractional seconds and `+hh:mm` offsets.
 */
internal fun rfc3339Ms(text: String): Long? {
    val m = Regex("""(\d{4})-(\d{2})-(\d{2})[Tt](\d{2}):(\d{2}):(\d{2})(\.\d+)?([Zz]|[+-]\d{2}:\d{2})""").matchEntire(text) ?: return null
    val g = m.groupValues
    val cal = java.util.GregorianCalendar(java.util.TimeZone.getTimeZone("UTC")).apply {
        isLenient = false
        clear()
        set(g[1].toInt(), g[2].toInt() - 1, g[3].toInt(), g[4].toInt(), g[5].toInt(), g[6].toInt())
    }
    val base = runCatching { cal.timeInMillis }.getOrNull() ?: return null
    val frac = if (g[7].isEmpty()) 0L else (g[7].substring(1) + "00").substring(0, 3).toLong()
    val offset = if (g[8].equals("Z", true)) 0L else {
        val sign = if (g[8][0] == '-') -1 else 1
        sign * (g[8].substring(1, 3).toLong() * 60 + g[8].substring(4, 6).toLong()) * 60_000L
    }
    return base + frac - offset
}
