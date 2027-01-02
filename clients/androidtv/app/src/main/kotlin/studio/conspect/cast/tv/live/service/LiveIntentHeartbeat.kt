package studio.conspect.cast.tv.live.service

/** Stamp persistence writes with current run and heartbeat metadata. */
internal object LiveIntentHeartbeat {
    fun stamp(intent: LiveIntent, nowMs: Long, batteryPercent: Int, charging: Boolean, everSent: Boolean): LiveIntent =
        intent.copy(
            aliveAtMs = nowMs,
            batteryPercent = batteryPercent,
            charging = charging,
            sent = intent.sent || everSent,
        )
}
