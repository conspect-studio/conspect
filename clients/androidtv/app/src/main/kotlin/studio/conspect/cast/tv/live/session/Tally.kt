package studio.conspect.cast.tv.live.session

import org.json.JSONObject

/**
 * Tally from the engine (docs/architecture/source-tally.md, branch source-tally): `GET /api/v1/sources/{id}/tally`,
 * SSE with the ces1 Bearer header.
 * - Every connect starts with one `tally` snapshot, `retry: 2000`, `id: 1`; then a `tally` on every change, id rising.
 * - `: hb` every second while nothing changes; 2 s of silence means unknown.
 * - `event: ended {"reason":"<slug>"}` then close: a session-ending slug or `revoked`.
 * - Payload `{source_id, state, audible, programmes}`.
 * Pure parsing and policy; the transport is [TallyClient].
 */
internal enum class TallyState(val wire: String) {
    ON_PROGRAMME("on_programme"), ON_PREVIEW("on_preview"), NOT_USED("not_used"), UNKNOWN("unknown");
    companion object { fun of(s: String?) = entries.firstOrNull { it.wire == s } ?: UNKNOWN }
}

internal data class Tally(val state: TallyState, val audible: Boolean, val programmes: List<String>) {
    /** Heard but not seen: not_used + audible. */
    val heardNotSeen: Boolean get() = state == TallyState.NOT_USED && audible

    companion object {
        val UNKNOWN = Tally(TallyState.UNKNOWN, false, emptyList())
        fun parse(json: String): Tally = parseFor(json, null)

        /** [sourceId]: a payload about another source is unknown for us (never shown as our own tally). */
        fun parseFor(json: String, sourceId: String?): Tally {
            val o = JSONObject(json)
            if (sourceId != null && o.has("source_id") && o.optString("source_id") != sourceId) return UNKNOWN
            val state = TallyState.of(o.optString("state"))
            val arr = o.optJSONArray("programmes")
            val names = if (arr == null) emptyList() else (0 until arr.length()).map { arr.getString(it) }
            // audible is always false when unknown; programmes only for on_programme.
            return Tally(state, state != TallyState.UNKNOWN && o.optBoolean("audible"),
                if (state == TallyState.ON_PROGRAMME) names else emptyList())
        }
    }
}

internal sealed class TallyEvent {
    data class Update(val tally: Tally, val snapshot: Boolean) : TallyEvent()
    data object Heartbeat : TallyEvent()
    data class Ended(val reason: String) : TallyEvent() {
        /** The engine says why the session ended: a human decision ([PersonReason]), else null. */
        val person: PersonReason? get() = PersonReason.entries.firstOrNull { it.code == reason }
        /** The credential was revoked: a person decision ([PersonReason.REVOKED]), never renewed by itself. */
        val revoked: Boolean get() = reason == "revoked"
    }
    data class Retry(val ms: Long) : TallyEvent()
}

/** Line-by-line SSE reader (text/event-stream). Feed each line without its terminator. */
internal class TallyStream(private val sourceId: String? = null) {
    private var event: String? = null
    private val data = StringBuilder()
    private var firstOfConnection = true

    /** The last `id:` seen on this connection (sent as Last-Event-ID on reconnect; the engine snapshots anyway). */
    var lastId: String? = null
        private set

    /** A new connection: its first tally is the snapshot. */
    fun reconnected() { firstOfConnection = true; event = null; data.setLength(0) }

    fun line(l: String): TallyEvent? {
        if (l.isEmpty()) return dispatch()
        if (l.startsWith(":")) return if (l.substring(1).trim() == "hb") TallyEvent.Heartbeat else null
        val i = l.indexOf(':')
        val field = if (i < 0) l else l.substring(0, i)
        val value = if (i < 0) "" else l.substring(i + 1).removePrefix(" ")
        when (field) {
            "event" -> event = value
            "data" -> { if (data.isNotEmpty()) data.append('\n'); data.append(value) }
            "id" -> if ('\u0000' !in value) lastId = value
            "retry" -> return value.toLongOrNull()?.takeIf { it in 100..60_000 }?.let { TallyEvent.Retry(it) }
        }
        return null
    }

    private fun dispatch(): TallyEvent? {
        val e = event ?: "message"
        val d = data.toString()
        event = null; data.setLength(0)
        if (d.isEmpty()) return null
        return runCatching {
            when (e) {
                "tally" -> TallyEvent.Update(Tally.parseFor(d, sourceId), firstOfConnection).also { firstOfConnection = false }
                "ended" -> TallyEvent.Ended(JSONObject(d).optString("reason", "session-ended"))
                else -> null
            }
        }.getOrNull()
    }
}

/**
 * The tally shown to the user: no fresh event or heartbeat for [staleMs] means unknown, never a stale "on air".
 * 2 s per the contract (heartbeat every second).
 */
internal class TallyWatch(private val staleMs: Long = STALE_MS) {
    companion object { const val STALE_MS = 2_000L }
    private var last: Tally = Tally.UNKNOWN
    private var seenMs: Long? = null
    fun on(e: TallyEvent, nowMs: Long) {
        when (e) {
            is TallyEvent.Update -> { last = e.tally; seenMs = nowMs }
            TallyEvent.Heartbeat -> if (seenMs != null) seenMs = nowMs
            is TallyEvent.Ended -> { last = Tally.UNKNOWN; seenMs = null }
            is TallyEvent.Retry -> {}
        }
    }
    fun disconnected() { seenMs = null }
    fun shown(nowMs: Long): Tally = seenMs?.takeIf { nowMs - it <= staleMs }?.let { last } ?: Tally.UNKNOWN
}

/** What to do after a tally connection ended or was refused. Never stops the broadcast: tally is information. */
internal sealed class TallyNext {
    /** Reconnect after [delayMs] (the server's `retry:` or the backoff). */
    data class Reconnect(val delayMs: Long) : TallyNext()
    /** The session credential is gone (401, 410 session-ended): reconnect only with a renewed session. */
    data object NeedsSession : TallyNext()
    /** A human decision ended the session: show it; the publish leg's own hold handles the rest. */
    data class Person(val reason: PersonReason) : TallyNext()
    /** 403: this credential may not see this source. Not retried with the same session. */
    data object Forbidden : TallyNext()
    /**
     * `ended {"reason":"replaced"}` (source-tally): a newer stream of the same session for the same source took this
     * one's place. Terminal for this stream, never reconnected by itself: two streams would evict each other for ever.
     * Shown as unknown; the next user action or session renewal may open a stream again.
     */
    data object Replaced : TallyNext()
}

/**
 * Reconnect policy for the tally stream. [retryMs] follows the server's `retry:` (2000); a refused or failed connect
 * backs off up to 30 s; 429 too-many-streams waits at least 10 s (another stream of ours is still open).
 */
internal class TallyPolicy(private var retryMs: Long = 2_000) {
    private var failures = 0

    fun retry(ms: Long) { retryMs = ms }
    fun connected() { failures = 0 }

    fun afterEnd(e: TallyEvent.Ended): TallyNext = when {
        e.reason == "replaced" -> TallyNext.Replaced
        e.person != null -> TallyNext.Person(checkNotNull(e.person))
        e.reason == "session-ended" -> TallyNext.NeedsSession
        else -> TallyNext.NeedsSession
    }

    /** The stream dropped or the connect failed with [status] (null: network). */
    fun afterFailure(status: Int?, problemSlug: String?): TallyNext {
        when (status) {
            401 -> return TallyNext.NeedsSession
            403 -> return TallyNext.Forbidden
            410 -> return PersonReason.entries.firstOrNull { it.code == problemSlug }?.let { TallyNext.Person(it) }
                ?: TallyNext.NeedsSession
        }
        val backoff = minOf(30_000L, retryMs shl minOf(failures, 4))
        failures++
        return TallyNext.Reconnect(if (status == 429) maxOf(10_000L, backoff) else backoff)
    }
}
