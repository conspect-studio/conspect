package studio.conspect.cast.tv.live.service

import org.json.JSONObject
import java.io.File

/**
 * The user's live intent, persisted so a killed or crashed process can offer "Broadcast interrupted, tap to resume"
 * (owner decision, #1070). Holds no credential and no URL: only ids and what the user chose. Written atomically.
 * Cleared only by the user's explicit stop.
 */
internal data class LiveIntent(
    val engineId: String,
    val objectId: String,
    val camera: Boolean,
    val mic: Boolean,
    val iso: Boolean,
    val returnOn: Boolean,
    val startedAtMs: Long,
    /** Wall clock of the last heartbeat while running (the service refreshes it every minute). */
    val aliveAtMs: Long = startedAtMs,
    /** False once the user stopped live while the ISO keeps recording. */
    val sending: Boolean = true,
    /** The studio's display name for the private notification ("Studio A"); never a host, URL or id. */
    val destination: String? = null,
) {
    init { require(camera || mic) { "nothing to send" } }

    fun toJson(): String = JSONObject().put("v", 1).put("engine", engineId).put("object", objectId)
        .put("camera", camera).put("mic", mic).put("iso", iso).put("return", returnOn).put("started", startedAtMs)
        .put("alive", aliveAtMs).put("sending", sending)
        .also { o -> destination?.let { o.put("destination", it) } }.toString()

    companion object {
        fun parse(json: String): LiveIntent? = runCatching {
            val o = JSONObject(json)
            require(o.getInt("v") == 1)
            LiveIntent(o.getString("engine"), o.getString("object"), o.getBoolean("camera"), o.getBoolean("mic"),
                o.getBoolean("iso"), o.getBoolean("return"), o.getLong("started"), o.optLong("alive", o.getLong("started")),
                o.optBoolean("sending", true), o.optString("destination").takeIf { it.isNotEmpty() })
        }.getOrNull()
    }
}

internal class LiveIntentStore(private val file: File) {
    @Synchronized fun save(i: LiveIntent) {
        val tmp = File(file.parentFile, file.name + ".tmp")
        tmp.writeText(i.toJson())
        check(tmp.renameTo(file)) { "intent not saved" }
    }

    @Synchronized fun load(): LiveIntent? = if (file.exists()) LiveIntent.parse(file.readText()) else null

    /** The user's explicit stop only. */
    @Synchronized fun clear() { file.delete() }
}

/** The last outcome to show once at the next launch ("Stopped by you", "Ended: battery"). */
internal class OutcomeStore(private val file: File) {
    @Synchronized fun record(o: Outcome) { file.writeText(o.name) }
    @Synchronized fun take(): Outcome? = if (!file.exists()) null else
        runCatching { Outcome.valueOf(file.readText().trim()) }.getOrNull().also { file.delete() }
}
