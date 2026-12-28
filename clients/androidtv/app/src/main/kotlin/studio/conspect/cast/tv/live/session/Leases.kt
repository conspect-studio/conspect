package studio.conspect.cast.tv.live.session

import org.json.JSONObject

/**
 * A transport ticket from the engine: a short-lived, single-use URL. [toString] never shows the URL.
 * [requestStartedMs] is when the request that produced it STARTED (monotonic ms), so slow responses or clock skew
 * never extend authorisation (same rule as the web player).
 */
internal class Lease(
    val id: String,
    val generation: Long,
    val url: String,
    val broadcast: String,
    val expiresInMs: Long,
    val requestStartedMs: Long,
    /** Play only: audio track name chosen from the lease (first AAC track), and the video track name. */
    val audioTrack: String? = null,
    val videoTrack: String? = "video",
) {
    init {
        require(url.startsWith("https://")) { "lease url must be https" }
        require(broadcast.isNotEmpty())
    }
    val timer: LeaseTimer get() = LeaseTimer(requestStartedMs, expiresInMs)
    override fun toString() = "Lease(id=$id, gen=$generation, broadcast=$broadcast, url=${Redact.origin(url)}/…)"

    companion object {
        /** `MoqLease` of `POST /api/v1/preview/outputs/{id}/moq` (engine-mix-minus). */
        fun parsePlay(json: String, startedMs: Long): Lease {
            val o = JSONObject(json)
            val audio = o.optJSONArray("audio")
            var track: String? = null
            if (audio != null) for (i in 0 until audio.length()) {
                val a = audio.getJSONObject(i)
                if (a.optString("codec").startsWith("mp4a.40.")) { track = a.getString("track"); break }
            }
            val video = o.optJSONObject("video")
            return Lease(o.getString("lease_id"), o.getLong("generation"), o.getString("url"), o.getString("broadcast"),
                o.getLong("expires_in_ms"), startedMs, track, if (video != null) "video" else null)
        }

        /** `POST /api/v1/sources/{id}/moq-publish` (moq-ingest, frozen). The ticket expiry bounds the dial. */
        fun parsePublish(json: String, startedMs: Long): Pair<Lease, PublishGrant> {
            val o = JSONObject(json)
            val tracks = o.getJSONObject("tracks")
            val lease = Lease(o.getString("lease_id"), o.getLong("generation"), o.getString("url"), o.getString("broadcast"),
                o.getLong("ticket_expires_in_ms"), startedMs, null, null)
            return lease to PublishGrant(tracks.optBoolean("camera"), tracks.optBoolean("mic"), o.getLong("expires_in_ms"))
        }
    }
}

internal data class PublishGrant(val camera: Boolean, val mic: Boolean, val sessionExpiresInMs: Long)

/** Where tickets come from. Production: the engine with the `ces1` session token. Tests/CI probe: a fixed list. */
internal interface LeaseSource {
    /** Throws [LeaseRefused] with a classified failure; never returns a lease whose URL is not https. */
    fun acquire(): Lease
    fun release(lease: Lease)
}

internal class LeaseRefused(val failure: LegFailure) : Exception("lease refused: $failure")

internal class LeaseConnection(val baseUrl: String, val token: String)

internal class EnginePlayLeases(private val http: EngineHttp, private val connection: () -> LeaseConnection,
    private val outputId: String, private val nowMs: () -> Long) : LeaseSource {
    constructor(http: EngineHttp, baseUrl: String, outputId: String, sessionToken: () -> String, nowMs: () -> Long) :
        this(http, { LeaseConnection(baseUrl, sessionToken()) }, outputId, nowMs) { require(baseUrl.startsWith("https://")) }
    private val origins = java.util.Collections.synchronizedMap(java.util.WeakHashMap<Lease, String>())
    private fun path(baseUrl: String): String {
        require(baseUrl.startsWith("https://")) { "engine base must be https" }
        return "$baseUrl/api/v1/preview/outputs/${enc(outputId)}/moq"
    }

    override fun acquire(): Lease {
        val started = nowMs()
        val current = connection()
        val origin = current.baseUrl
        val r = http.call("POST", path(origin), current.token)
        if (r.status != 201 && r.status != 200) throw LeaseRefused(r.failure())
        return Lease.parsePlay(checkNotNull(r.body), started).also { origins[it] = origin }
    }

    override fun release(lease: Lease) {
        val origin = origins.remove(lease) ?: return
        // Never address an old lease ID to the replacement engine. The old lease expires on its own.
        val current = connection()
        if (origin == current.baseUrl) http.call("DELETE", "${path(origin)}/${enc(lease.id)}?generation=${lease.generation}", current.token)
    }
}

internal class EnginePublishLeases(private val http: EngineHttp, private val base: () -> String, private val sourceId: String,
    private val sessionToken: () -> String, private val nowMs: () -> Long) : LeaseSource {
    /** A fixed engine address (tests, lab). The connected flow passes a supplier: a session renewal may move it. */
    constructor(http: EngineHttp, baseUrl: String, sourceId: String, sessionToken: () -> String, nowMs: () -> Long) :
        this(http, { baseUrl }, sourceId, sessionToken, nowMs) { require(baseUrl.startsWith("https://")) }
    private fun path(): String {
        val baseUrl = base()
        require(baseUrl.startsWith("https://")) { "engine base must be https" }
        return "$baseUrl/api/v1/sources/${enc(sourceId)}/moq-publish"
    }
    @Volatile var lastGrant: PublishGrant? = null
        private set

    override fun acquire(): Lease {
        val started = nowMs()
        val r = http.call("POST", path(), sessionToken())
        if (r.status != 201) throw LeaseRefused(r.failure())
        val (lease, grant) = Lease.parsePublish(checkNotNull(r.body), started)
        require(lease.broadcast == sourceId) { "lease for another broadcast" }
        lastGrant = grant
        return lease
    }

    override fun release(lease: Lease) {
        http.call("DELETE", "${path()}/${enc(lease.id)}?generation=${lease.generation}", sessionToken())
    }

    /** `GET …/moq-publish/{lease}`: the engine's own view, the only basis for showing "Sending". */
    fun status(lease: Lease): IngestStatus? {
        val r = http.call("GET", "${path()}/${enc(lease.id)}", sessionToken())
        return if (r.status == 200) runCatching { IngestStatus.parse(checkNotNull(r.body)) }.getOrNull() else null
    }
}

/** moq-ingest `GET /api/v1/sources/{id}/moq-publish/{lease}`. */
internal data class IngestStatus(val state: String, val video: Boolean, val audio: Boolean, val decodedKeyframe: Boolean,
    val droppedUnits: Long, val tally: String, val endReason: String?,
    /** Set with end_reason refused: wrong_namespace, ungranted_track, unsupported_codec, bad_catalog, … */
    val refusal: String? = null,
    /** Runtime limit hit in the last 5 s (frame_too_large, overflow, timestamp_jump, decode_error, …): live continues. */
    val degraded: String? = null,
    /** Time left on our reservation of the source after a loss. */
    val reservedMs: Long? = null) {
    val receiving: Boolean get() = state == "receiving"

    /**
     * What ended the session, as a leg failure, or null while it is not ended (moq-interop.md items 9-14). The four
     * person codes wait for a person; everything else, and any reason we do not know, redials with a fresh lease.
     */
    fun endFailure(): LegFailure? {
        val r = endReason ?: return null
        // moq-ingest's "revoked" is the TICKET (a fresh lease redials), not the engine session's revoked credential.
        if (r == "revoked") return LegFailure.TicketRejected(403)
        PersonReason.entries.firstOrNull { it.code.replace('-', '_') == r }?.let { return LegFailure.PersonNeeded(it) }
        return when (r) {
            "refused" -> LegFailure.Codec("refused by ingest policy" + (refusal?.let { ": $it" } ?: ""), IngestRefusal.of(refusal))
            "revoked" -> LegFailure.TicketRejected(403)
            "expired" -> LegFailure.TicketRejected(408)
            else -> LegFailure.Network("ended: " + r.take(32)) // closed, superseded, stopped, shutdown, unknown
        }
    }

    companion object {
        fun parse(json: String): IngestStatus {
            val o = JSONObject(json)
            val rx = o.optJSONObject("receiving")
            return IngestStatus(o.getString("state"), rx?.optBoolean("video") == true, rx?.optBoolean("audio") == true,
                o.optBoolean("decoded_keyframe"), o.optLong("dropped_units"), o.optString("tally", "unknown"),
                o.str("end_reason"), o.str("refusal"), o.str("degraded"),
                if (o.has("reserved_ms") && !o.isNull("reserved_ms")) o.optLong("reserved_ms") else null)
        }

        private fun JSONObject.str(k: String): String? = if (!has(k) || isNull(k)) null else optString(k).takeIf { it.isNotEmpty() }

    }
}

/**
 * MoQ application close codes from moq-ingest: 409 taken over, 410 operator ended, 423 member removed, 424 engine
 * unlinked (people); 403 revoked, 408 expired, 422 policy refusal (redial with a fresh lease). Unknown codes: null.
 */
internal fun closeCodeFailure(message: String?): LegFailure? {
    val code = message?.let { Regex("""app code=(\d+)""").find(it)?.groupValues?.get(1)?.toIntOrNull() } ?: return null
    return when (code) {
        409 -> LegFailure.PersonNeeded(PersonReason.TAKEN_OVER)
        410 -> LegFailure.PersonNeeded(PersonReason.OPERATOR_ENDED)
        423 -> LegFailure.PersonNeeded(PersonReason.MEMBER_REMOVED)
        424 -> LegFailure.PersonNeeded(PersonReason.ENGINE_UNLINKED)
        401, 403 -> LegFailure.TicketRejected(code)
        408 -> LegFailure.TicketRejected(408)
        422 -> LegFailure.Codec("refused by ingest policy")
        else -> null
    }
}

private fun enc(s: String) = java.net.URLEncoder.encode(s, "UTF-8").replace("+", "%20")
