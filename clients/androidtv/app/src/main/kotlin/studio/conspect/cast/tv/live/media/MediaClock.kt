package studio.conspect.cast.tv.live.media

/**
 * Publisher clock (#1070): one time base for camera and microphone, in microseconds from the first sample of the
 * session. Inputs are nanoseconds on CLOCK_MONOTONIC (`System.nanoTime`, which `AudioTimestamp.nanoTime` and an
 * encoder input surface without a realtime sensor use) or on CLOCK_BOOTTIME (`elapsedRealtimeNanos`, which a
 * camera with `SENSOR_INFO_TIMESTAMP_SOURCE_REALTIME` uses). [bootMinusMonoNs] converts between the two; it is
 * measured once per session and refreshed if the device slept (both clocks diverge only while suspended).
 *
 * The engine ingest resets to keyframe gating when a track goes backwards or jumps more than 5 s
 * (moq-interop.md publish rule 7), so every emitted stamp is strictly increasing per track and a gap of more than
 * [MAX_GAP_US] is reported, never hidden.
 */
internal class PublishClock(private val originMonoNs: Long, @Volatile var bootMinusMonoNs: Long) {
    companion object {
        const val MAX_GAP_US = 5_000_000L
    }

    enum class Domain { MONOTONIC, BOOTTIME }

    /** Microseconds since the session origin; may be negative for a sample captured just before it. */
    fun toUs(ns: Long, domain: Domain): Long {
        val mono = if (domain == Domain.BOOTTIME) ns - bootMinusMonoNs else ns
        return Math.floorDiv(mono - originMonoNs, 1_000L)
    }

    /** One per track. Not thread-safe: call from the track's encoder drain thread only. */
    inner class Track {
        private var last = Long.MIN_VALUE
        var jumps = 0L
            private set
        var nudged = 0L
            private set

        /**
         * The stamp to send for a capture time in microseconds since origin, or null to drop the sample (before the
         * origin). A stamp at or behind the previous one is nudged to previous + 1 µs, so MoQ sees a monotonic track
         * even when a codec repeats a timestamp.
         */
        fun stamp(us: Long): Long? {
            if (us < 0) return null
            if (last != Long.MIN_VALUE) {
                if (us <= last) { nudged++; last += 1; return last }
                if (us - last > MAX_GAP_US) jumps++
            }
            last = us
            return us
        }

        val lastUs: Long? get() = last.takeIf { it != Long.MIN_VALUE }
    }
}

/**
 * Microphone timestamps from frame counts: one AAC/Opus frame is a fixed number of samples, so a stamp is
 * `anchor + frames / rate`. The anchor comes from `AudioRecord.getTimestamp` (frame position at a monotonic time)
 * when the device provides it, otherwise from the read time minus the buffered duration. Drift between the audio
 * crystal and the system clock is corrected by re-anchoring only when it exceeds [REANCHOR_US], so steady output
 * stays sample-exact.
 */
internal class AudioStamps(private val sampleRate: Int) {
    companion object { const val REANCHOR_US = 20_000L }
    init { require(sampleRate > 0) }

    private var anchorUs = Long.MIN_VALUE
    private var anchorFrame = 0L
    var reanchors = 0L
        private set

    /** [framePosition] is the index of the first frame of a block captured at about [observedUs]. */
    fun stampFor(framePosition: Long, observedUs: Long): Long {
        if (anchorUs == Long.MIN_VALUE) { anchorUs = observedUs; anchorFrame = framePosition }
        val predicted = anchorUs + (framePosition - anchorFrame) * 1_000_000L / sampleRate
        if (kotlin.math.abs(predicted - observedUs) > REANCHOR_US) {
            reanchors++
            anchorUs = observedUs; anchorFrame = framePosition
            return observedUs
        }
        return predicted
    }
}

/**
 * Player clock: audio master when audio plays, else the system clock. Maps a media timestamp (µs, the engine's
 * output clock) to the monotonic nanosecond at which it should be shown, holding a fixed [latencyUs] jitter
 * allowance. Video renders through `releaseOutputBuffer(index, renderTimeNs)`.
 */
internal class PlaybackClock(private val latencyUs: Long) {
    private var baseMediaUs = Long.MIN_VALUE
    private var baseMonoNs = 0L

    val anchored: Boolean get() = baseMediaUs != Long.MIN_VALUE

    /** First frame (or a resync after a stall): media time [mediaUs] plays [latencyUs] after [nowNs]. */
    fun anchor(mediaUs: Long, nowNs: Long) {
        baseMediaUs = mediaUs
        baseMonoNs = nowNs + latencyUs * 1_000L
    }

    fun reset() { baseMediaUs = Long.MIN_VALUE }

    /**
     * Audio master: the AudioTrack reports that the sample with media time [mediaUs] reached the DAC at
     * [presentedNs]. Re-anchor so video follows audio. Small corrections only (half the allowance per step).
     */
    fun followAudio(mediaUs: Long, presentedNs: Long) {
        if (!anchored) { baseMediaUs = mediaUs; baseMonoNs = presentedNs; return }
        val error = presentedNs - renderAtNs(mediaUs)
        val limit = latencyUs * 500L
        baseMonoNs += error.coerceIn(-limit, limit)
    }

    fun renderAtNs(mediaUs: Long): Long {
        check(anchored)
        return baseMonoNs + (mediaUs - baseMediaUs) * 1_000L
    }

    /** Media time being shown now. */
    fun mediaNowUs(nowNs: Long): Long {
        check(anchored)
        return baseMediaUs + Math.floorDiv(nowNs - baseMonoNs, 1_000L)
    }
}

/** What to do with one decoded video frame given the clock. */
internal enum class FrameAction { RENDER, DROP }

internal fun videoAction(renderAtNs: Long, nowNs: Long, lateLimitNs: Long = 40_000_000L): FrameAction =
    if (nowNs - renderAtNs > lateLimitNs) FrameAction.DROP else FrameAction.RENDER
