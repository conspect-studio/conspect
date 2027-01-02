package studio.conspect.cast.tv.live.service

/**
 * Heat and battery: degrade, never stop (owner decision, #1070). Steps, mildest first: lower bitrate, lower
 * resolution (half size), lowest resolution (320x180). EVERY step keeps the configured frame rate (owner rule, #1156:
 * a rate below the output rate is a total failure of the output; lead: half frame rate is never automatic).
 * A step down applies at once; a step up waits [upHoldMs] of better conditions so the ladder does not flip. Pure; the
 * service feeds PowerManager thermal status (API 29+) and the battery broadcast.
 *
 * Battery never ends a broadcast and never takes the picture away (lead, #1070): 15 % or less unplugged is half size,
 * 10 % or less (down to the phone switching itself off) the lowest size, at the full rate. The person is warned at
 * 15, 10 and 5 % ([BatteryWarning]); only Android's own shutdown ends it (LiveEvent.PhoneShutdown).
 *
 * AUDIO_ONLY (video off, live continues) is unchanged pending the owner's decision (lead with Troy). Every way to it:
 * - heat: THERMAL_STATUS_EMERGENCY (5) or SHUTDOWN (6), from this governor;
 * - the supervisor (LiveSupervisor, not this class): the engine refuses video at the lowest rung of its ladder
 *   (an ENCODING hold) while audio is wanted; video is retried every 2 min.
 * A slow encoder never reaches it ([EncoderLoad] stops at LOWEST_RESOLUTION).
 */
internal enum class DeviceStep { FULL, LOWER_BITRATE, LOWER_RESOLUTION, LOWEST_RESOLUTION, AUDIO_ONLY }

internal data class DeviceFacts(
    /** PowerManager.THERMAL_STATUS_* (0 none … 6 shutdown); null below API 29. */
    val thermal: Int?,
    val batteryPercent: Int,
    val charging: Boolean,
    /** A floor asked for by a slow encoder ([EncoderLoad]); never above LOWEST_RESOLUTION. */
    val encoder: DeviceStep = DeviceStep.FULL,
)

internal class DeviceGovernor(private val upHoldMs: Long = 60_000) {
    var step = DeviceStep.FULL
        private set
    /** For each step: since when the target has stayed at or below it (null while the target is above it). */
    private val atOrBelowSince = arrayOfNulls<Long>(DeviceStep.entries.size)

    fun target(f: DeviceFacts): DeviceStep {
        val heat = when (f.thermal ?: 0) {
            0, 1 -> DeviceStep.FULL              // none, light
            2 -> DeviceStep.LOWER_BITRATE        // moderate
            3 -> DeviceStep.LOWER_RESOLUTION     // severe
            4 -> DeviceStep.LOWEST_RESOLUTION    // critical
            else -> DeviceStep.AUDIO_ONLY        // emergency, shutdown (unchanged, see above)
        }
        val battery = when {
            f.charging -> DeviceStep.FULL
            f.batteryPercent <= 10 -> DeviceStep.LOWEST_RESOLUTION
            f.batteryPercent <= 15 -> DeviceStep.LOWER_RESOLUTION
            else -> DeviceStep.FULL
        }
        return maxOf(heat, battery, f.encoder)
    }

    /**
     * Returns the step to apply now. Down: at once. Up: straight to the lowest step whose condition has held for
     * [upHoldMs]. The clock for each level starts when its own cause cleared, so a ladder of causes recovers
     * [upHoldMs] after the last one clears, not one rung per [upHoldMs].
     */
    fun update(f: DeviceFacts, nowMs: Long): DeviceStep {
        val t = target(f)
        for (l in DeviceStep.entries) atOrBelowSince[l.ordinal] = if (t <= l) atOrBelowSince[l.ordinal] ?: nowMs else null
        step = when {
            t >= step -> t
            else -> DeviceStep.entries.first { l -> l >= t && (l == step || nowMs - atOrBelowSince[l.ordinal]!! >= upHoldMs) }
        }
        return step
    }
}

/** The one line the service logs when the device facts it acts on change (pure; no ids, no names). */
internal object DeviceLine {
    fun of(f: DeviceFacts, step: DeviceStep, warning: Int?): String =
        "device battery=${f.batteryPercent} plugged=${f.charging} thermal=${f.thermal ?: -1} step=$step warning=${warning ?: "-"}"
}
