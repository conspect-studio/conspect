package studio.conspect.cast.tv.live.session

import org.json.JSONObject

/**
 * Tally from the engine (engine-mix-minus, branch source-tally): `GET /api/v1/sources/{id}/tally`, SSE with the ces1
 * Bearer header. Every connect starts with a snapshot (ids restart at 1 per connection); `: hb` every second while
 * nothing changes; `event: ended` when the session ends. Pure parsing; the transport lives with the engine client.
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
        fun parse(json: String): Tally {
            val o = JSONObject(json)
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
    data class Ended(val reason: String) : TallyEvent()
    data class Retry(val ms: Long) : TallyEvent()
}

/** Line-by-line SSE reader (text/event-stream). Feed each line without its terminator. */
internal class TallyStream {
    private var event: String? = null
    private val data = StringBuilder()
    private var firstOfConnection = true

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
                "tally" -> TallyEvent.Update(Tally.parse(d), firstOfConnection).also { firstOfConnection = false }
                "ended" -> TallyEvent.Ended(JSONObject(d).optString("reason", "session_ended"))
                else -> null
            }
        }.getOrNull()
    }
}

/**
 * The tally shown to the user: no fresh event or heartbeat for [staleMs] means unknown, never a stale "on air".
 */
internal class TallyWatch(private val staleMs: Long = 3_000) {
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
