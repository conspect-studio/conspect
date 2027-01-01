package studio.conspect.cast.tv.live.service

import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.io.RandomAccessFile

/**
 * Local broadcast metadata, written atomically. After process death, it lets the app report an interruption without
 * restarting capture. It holds no credential or URL.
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
    /**
     * Media of this broadcast reached the studio at least once. Persisted so an ending recorded after the process died
     * (the next app start, the watchdog) never says "You stopped live" about a start that never sent (lead, run
     * 51890651300). Files written before this field read as sent (the old assumption).
     */
    val sent: Boolean = false,
    /** Battery level at the last save (heartbeat, and each level change at 15 % or less), -1 unknown. */
    val batteryPercent: Int = -1,
    val charging: Boolean = false,
    /** The camera chosen on the live screen before going live (null: the back camera). */
    val cameraId: String? = null,
    /** One live-process start, stable across heartbeat and ISO-only updates. Older files have no watchdog binding. */
    val watchId: String? = null,
) {
    init { require(camera || mic) { "nothing to send" } }

    /** The last stored level says the phone was about to die: [FLAT_PERCENT] or less and not charging. */
    fun diedFlat(): Boolean = batteryPercent in 0..FLAT_PERCENT && !charging

    fun toJson(): String = JSONObject().put("v", 1).put("engine", engineId).put("object", objectId)
        .put("camera", camera).put("mic", mic).put("iso", iso).put("return", returnOn).put("started", startedAtMs)
        .put("alive", aliveAtMs).put("sending", sending).put("sent", sent).put("battery", batteryPercent).put("charging", charging)
        .also { o -> destination?.let { o.put("destination", it) }; cameraId?.let { o.put("camera_id", it) }
            watchId?.let { o.put("watch_id", it) } }.toString()

    companion object {
        /** A level at which a phone that then rebooted is taken to have died of its battery. */
        const val FLAT_PERCENT = 3

        fun parse(json: String): LiveIntent? = runCatching {
            val o = JSONObject(json)
            require(o.getInt("v") == 1)
            LiveIntent(o.getString("engine"), o.getString("object"), o.getBoolean("camera"), o.getBoolean("mic"),
                o.getBoolean("iso"), o.getBoolean("return"), o.getLong("started"), o.optLong("alive", o.getLong("started")),
                o.optBoolean("sending", true), o.optString("destination").takeIf { it.isNotEmpty() }, o.optBoolean("sent", true),
                o.optInt("battery", -1), o.optBoolean("charging", false), o.optString("camera_id").takeIf { it.isNotEmpty() },
                o.optString("watch_id").takeIf { it.isNotEmpty() })
        }.getOrNull()
    }
}

internal class LiveIntentStore(private val file: File) {
    fun save(i: LiveIntent, afterReplace: (() -> Unit)? = null) = locked {
        val tmp = File(file.parentFile, file.name + ".tmp")
        tmp.writeText(i.toJson())
        if (!tmp.renameTo(file)) throw IOException("intent not saved")
        afterReplace?.invoke()
    }

    fun load(): LiveIntent? = locked { read() }

    /** Discard the saved intent when it no longer represents an active or unacknowledged broadcast. */
    fun clear() = locked { delete() }

    /** Compare and apply effects against the current intent before another writer can replace it. */
    fun withCurrent(matches: (LiveIntent) -> Boolean, apply: (LiveIntent, clear: () -> Unit) -> Unit): Boolean = locked {
        val current = read()?.takeIf(matches) ?: return@locked false
        apply(current, ::delete)
        true
    }

    private fun read(): LiveIntent? = if (file.exists()) LiveIntent.parse(file.readText()) else null

    private fun delete() {
        if (file.exists() && !file.delete()) throw IOException("intent not cleared")
    }

    // Lock a stable inode, not the intent that save renames. The process monitor also covers separate store
    // instances: FileChannel throws instead of waiting for overlapping locks within the same JVM.
    private fun <T> locked(block: () -> T): T = synchronized(processLock) {
        RandomAccessFile(File(file.parentFile, file.name + ".lock"), "rw").use { lock ->
            lock.channel.lock().use { block() }
        }
    }

    private companion object { val processLock = Any() }
}

/**
 * The last broadcast's outcome, shown once at the next live screen ("Stopped by you", "Ended: battery"), tied to the
 * broadcast it belongs to: its start time, whether it ever sent, and when it ended. A screen shows it only when it is
 * recent ([OutcomeNote]); a broadcast that never sent is never "Stopped by you" but "Didn't go live", with the failure.
 */
internal data class OutcomeRecord(val outcome: Outcome, val broadcastStartedAtMs: Long, val endedAtMs: Long,
    val everSent: Boolean, val failure: String? = null, val isoOnlyAtInterruption: Boolean = false) {
    companion object {
        /** An ending recorded from the persisted intent alone (the live process is gone): whether it sent is persisted. */
        fun afterDeath(outcome: Outcome, intent: LiveIntent, nowMs: Long) =
            OutcomeRecord(outcome, intent.startedAtMs, nowMs, everSent = intent.sent,
                isoOnlyAtInterruption = outcome == Outcome.INTERRUPTED && intent.iso && !intent.sending)
    }
}

internal class OutcomeStore(private val file: File) {
    @Synchronized fun record(r: OutcomeRecord) {
        file.writeText(JSONObject().put("v", 2).put("outcome", r.outcome.name).put("started", r.broadcastStartedAtMs)
            .put("ended", r.endedAtMs).put("sent", r.everSent).put("iso_only_at_interruption", r.isoOnlyAtInterruption)
            .also { o -> r.failure?.let { o.put("failure", it) } }.toString())
    }
    /**
     * Read, kept until [clear] (dismissed, or the next Go live): an ending the person did not choose may only be seen
     * an hour later. An old-format or unreadable file is dropped: it cannot be tied to a broadcast.
     */
    @Synchronized fun peek(): OutcomeRecord? = if (!file.exists()) null else runCatching {
        val o = JSONObject(file.readText())
        require(o.getInt("v") == 2)
        OutcomeRecord(Outcome.valueOf(o.getString("outcome")), o.getLong("started"), o.getLong("ended"),
            o.getBoolean("sent"), o.optString("failure").takeIf { it.isNotEmpty() }, o.optBoolean("iso_only_at_interruption", false))
    }.getOrNull().also { if (it == null) file.delete() }

    @Synchronized fun clear() { file.delete() }
}

/**
 * What the live screen says about the last broadcast (lead, design gate 2: "Stopped by you" appeared when the user had
 * stopped nothing; the start had never sent). Pure.
 * - The person's own stop: shown for [FRESH_MS] only (they know; a leftover is not news).
 * - Anything they did not choose (a start that never sent, battery): shown until dismissed or the next Go live.
 * - Never sent: "Didn't go live", with what failed when known; never "Stopped by you".
 * - Otherwise the outcome, with how long it ran.
 */
internal object OutcomeNote {
    const val FRESH_MS = 10 * 60_000L

    fun text(r: OutcomeRecord?, nowMs: Long): String? {
        if (r == null) return null
        val ownStop = r.outcome == Outcome.STOPPED_BY_YOU && r.everSent
        if (ownStop && nowMs - r.endedAtMs !in 0..FRESH_MS) return null
        // A late tap on "interrupted" (lead): it ended when the app was lost; say so, and that it is not live now.
        if (r.outcome == Outcome.INTERRUPTED) {
            val ago = ((nowMs - r.endedAtMs) / 60_000).coerceAtLeast(0)
            val whenText = if (ago < 1) "just now" else "$ago min ago"
            return if (r.isoOnlyAtInterruption) "Recording interrupted $whenText · may be incomplete · not live now"
                else "Broadcast ended $whenText · the app was closed · not live now"
        }
        if (r.outcome == Outcome.ISO_FAILED) return "ISO recording failed" + (r.failure?.let { " · $it" } ?: "")
        if (!r.everSent) return "Didn't go live" + (r.failure?.let { " · $it" } ?: " · nothing was sent")
        val mins = ((r.endedAtMs - r.broadcastStartedAtMs) / 60_000).coerceAtLeast(0)
        val ran = if (mins < 1) "under a minute" else "$mins min"
        return when (r.outcome) {
            Outcome.STOPPED_BY_YOU -> "You stopped live after $ran"
            Outcome.ENDED_BATTERY -> "Ended: battery low, after $ran"
            Outcome.PHONE_OFF -> "Ended: the phone was switched off, after $ran"
            Outcome.INTERRUPTED -> "Broadcast ended · not live now"
            Outcome.ISO_FAILED -> "ISO recording failed" + (r.failure?.let { " · $it" } ?: "")
        }
    }
}
