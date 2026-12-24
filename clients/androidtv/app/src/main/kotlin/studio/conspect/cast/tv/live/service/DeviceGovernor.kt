package studio.conspect.cast.tv.live.service

/**
 * Heat and battery: degrade, never stop (owner decision, #1070). Steps, mildest first: lower bitrate, lower frame
 * rate, lower resolution, audio only. A step down applies at once; a step up waits [upHoldMs] of better conditions so
 * the ladder does not flip. Pure; the service feeds PowerManager thermal status (API 29+) and the battery broadcast.
 */
internal enum class DeviceStep { FULL, LOWER_BITRATE, LOWER_FRAME_RATE, LOWER_RESOLUTION, AUDIO_ONLY }

internal data class DeviceFacts(
    /** PowerManager.THERMAL_STATUS_* (0 none … 6 shutdown); null below API 29. */
    val thermal: Int?,
    val batteryPercent: Int,
    val charging: Boolean,
)

internal class DeviceGovernor(private val upHoldMs: Long = 60_000) {
    var step = DeviceStep.FULL
        private set
    private var betterSinceMs: Long? = null

    fun target(f: DeviceFacts): DeviceStep {
        val heat = when (f.thermal ?: 0) {
            0, 1 -> DeviceStep.FULL              // none, light
            2 -> DeviceStep.LOWER_BITRATE        // moderate
            3 -> DeviceStep.LOWER_FRAME_RATE     // severe
            4 -> DeviceStep.LOWER_RESOLUTION     // critical
            else -> DeviceStep.AUDIO_ONLY        // emergency, shutdown
        }
        val battery = when {
            f.charging -> DeviceStep.FULL
            f.batteryPercent <= 5 -> DeviceStep.AUDIO_ONLY
            f.batteryPercent <= 10 -> DeviceStep.LOWER_RESOLUTION
            f.batteryPercent <= 15 -> DeviceStep.LOWER_FRAME_RATE
            else -> DeviceStep.FULL
        }
        return maxOf(heat, battery)
    }

    /** Returns the step to apply now. */
    fun update(f: DeviceFacts, nowMs: Long): DeviceStep {
        val t = target(f)
        when {
            t > step -> { step = t; betterSinceMs = null }
            t < step -> {
                val since = betterSinceMs ?: nowMs.also { betterSinceMs = it }
                if (nowMs - since >= upHoldMs) { step = DeviceStep.entries[step.ordinal - 1]; betterSinceMs = if (t < step) nowMs else null }
            }
            else -> betterSinceMs = null
        }
        return step
    }
}
