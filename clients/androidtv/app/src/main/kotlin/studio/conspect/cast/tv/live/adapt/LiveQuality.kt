package studio.conspect.cast.tv.live.adapt

/**
 * Adaptive live quality (#1070 slice 3). Pure: fed one [LinkSample] per second from `MoqSession.stats()` (or the
 * WebRTC stats), it returns the [Rung] and video bitrate to use. Order of escape: bitrate first, then resolution,
 * never the frame rate (owner rule, #1156); recovery climbs back in reverse order, slowly. An audio reserve is always subtracted first.
 *
 * Hysteresis: going down needs [downAfter] consecutive bad samples (or one severe one), going up needs [upAfter]
 * consecutive good ones and a headroom margin, and any step up is followed by a [holdAfterUp] probation in which a
 * single bad sample sends it back down and doubles the next wait (exponential back-off against oscillation).
 */
internal data class LinkSample(
    /** Congestion-controller send estimate, bits/s. Null when the transport does not report it. */
    val estimatedSendRateBps: Long?,
    val rttUs: Long?,
    /** Cumulative counters; the controller differentiates them. */
    val packetsSent: Long?,
    val packetsLost: Long?,
)

internal data class Rung(val width: Int, val height: Int, val fps: Int) {
    val pixelsPerSecond: Long get() = width.toLong() * height * fps
    override fun toString() = "${height}p$fps"
}

internal data class QualityDecision(
    val rung: Rung,
    val videoBitrateBps: Int,
    val audioBitrateBps: Int,
    val reason: Reason,
) {
    enum class Reason { START, HOLD, BITRATE_DOWN, BITRATE_UP, STEP_DOWN, STEP_UP, FLOOR, EXTERNAL_CAP }
}

internal class QualityPolicy(
    /** Ordered best first, e.g. 1080p30, 720p30, 540p30, 360p30, 180p30. Built by [ladder]. */
    val rungs: List<Rung>,
    val audioReserveBps: Int = 96_000,
    /** Fraction of the send estimate given to video after the audio reserve (protocol overhead, retransmits). */
    val utilisation: Double = 0.80,
    /** Bits per pixel per frame bounds: below min the rung looks bad (step down), above max it is wasteful. */
    val minBpp: Double = 0.045,
    val maxBpp: Double = 0.11,
    val lossBad: Double = 0.05,
    val lossSevere: Double = 0.15,
    val rttBadUs: Long = 400_000,
    val downAfter: Int = 2,
    val upAfter: Int = 8,
    val upHeadroom: Double = 1.30,
    val holdAfterUp: Int = 6,
    val floorVideoBps: Int = 150_000,
) {
    init {
        require(rungs.isNotEmpty())
        require(rungs.zipWithNext().all { (a, b) -> a.pixelsPerSecond >= b.pixelsPerSecond }) { "rungs best first" }
    }

    fun minBitrate(r: Rung) = maxOf(floorVideoBps, (r.pixelsPerSecond * minBpp).toInt())
    fun maxBitrate(r: Rung) = maxOf(minBitrate(r), (r.pixelsPerSecond * maxBpp).toInt())

    companion object {
        /**
         * Ladder below the top [Rung] the camera and encoder support together, best first. Owner rule (#1156): no
         * rung below the output rate. Every rung keeps the top's rate, down to 180p (320x180). The one rate step
         * allowed: a top above 30 fps to 30, and only when [programmeFps] (the engine's programme rate) is known and
         * 30 or lower; unknown, no rate step at all. 16:9, even widths, never above the top rung in either dimension.
         */
        fun ladder(top: Rung, programmeFps: Int? = null): List<Rung> {
            fun w(h: Int) = if (h == top.height) top.width else (h * 16 / 9 + 1) / 2 * 2
            val out = ArrayList<Rung>()
            out += top
            val base = if (top.fps > 30 && programmeFps != null && programmeFps <= 30) 30 else top.fps
            if (top.fps > base) out += Rung(top.width, top.height, base)
            for (h in listOf(1440, 1080, 720, 540, 360, 180).filter { it < top.height }) out += Rung(w(h), h, base)
            return out.distinct().sortedByDescending { it.pixelsPerSecond }
        }
    }
}

internal class LiveQualityController(private val policy: QualityPolicy, start: Rung = policy.rungs.first()) {
    private var index = policy.rungs.indexOf(start).also { require(it >= 0) }
    private var bitrate = policy.maxBitrate(start)
    private var bad = 0
    private var good = 0
    private var probation = 0
    private var upWait = policy.upAfter
    private var lastSent: Long? = null
    private var lastLost: Long? = null
    /** Hard cap from outside (thermal, battery, user). Null means none. */
    var externalCap: Rung? = null

    val rung: Rung get() = policy.rungs[index]
    val videoBitrateBps: Int get() = bitrate

    fun initial() = QualityDecision(rung, bitrate, policy.audioReserveBps, QualityDecision.Reason.START)

    /** Loss fraction over the last interval, or null when counters are missing or did not advance. */
    private fun loss(s: LinkSample): Double? {
        val sent = s.packetsSent; val lost = s.packetsLost
        val ls = lastSent; val ll = lastLost
        lastSent = sent; lastLost = lost
        if (sent == null || lost == null || ls == null || ll == null) return null
        val ds = sent - ls; val dl = lost - ll
        if (ds <= 0 || dl < 0) return null
        return dl.toDouble() / (ds + dl)
    }

    fun update(s: LinkSample): QualityDecision {
        val loss = loss(s)
        val budget = s.estimatedSendRateBps?.let { ((it - policy.audioReserveBps) * policy.utilisation).toLong() }
        val severe = (loss != null && loss >= policy.lossSevere)
        val congested = severe || (loss != null && loss >= policy.lossBad) ||
            (s.rttUs != null && s.rttUs >= policy.rttBadUs) || (budget != null && budget < bitrate)

        // An external cap applies at once.
        externalCap?.let { cap ->
            val capIndex = policy.rungs.indexOfFirst { it.pixelsPerSecond <= cap.pixelsPerSecond }
                .let { if (it < 0) policy.rungs.lastIndex else it }
            if (index < capIndex) {
                index = capIndex
                bitrate = minOf(bitrate, policy.maxBitrate(rung))
                reset()
                return decision(QualityDecision.Reason.EXTERNAL_CAP)
            }
        }

        if (congested) {
            good = 0
            bad++
            if (probation > 0) {
                // Failed probation: back down immediately and wait twice as long before the next try.
                probation = 0
                upWait = minOf(upWait * 2, 120)
                return stepDown(budget)
            }
            if (bad >= policy.downAfter || severe) {
                bad = 0
                return stepDown(budget)
            }
            return decision(QualityDecision.Reason.HOLD)
        }

        bad = 0
        if (probation > 0) probation--
        good++
        if (good < upWait || budget == null) return decision(QualityDecision.Reason.HOLD)
        // Climb only with headroom over what the next level costs.
        val max = policy.maxBitrate(rung)
        if (bitrate < max) {
            val next = minOf(max, (bitrate * 1.15).toInt() + 1)
            if (budget >= next * policy.upHeadroom) {
                bitrate = next
                good = 0
                probation = policy.holdAfterUp
                return decision(QualityDecision.Reason.BITRATE_UP)
            }
            return decision(QualityDecision.Reason.HOLD)
        }
        if (index > 0) {
            val up = policy.rungs[index - 1]
            if (externalCap?.let { up.pixelsPerSecond > it.pixelsPerSecond } == true) return decision(QualityDecision.Reason.HOLD)
            val need = policy.minBitrate(up)
            if (budget >= need * policy.upHeadroom) {
                index--
                bitrate = maxOf(need, minOf(bitrate, policy.maxBitrate(up)))
                good = 0
                probation = policy.holdAfterUp
                return decision(QualityDecision.Reason.STEP_UP)
            }
        }
        if (good >= upWait * 4) upWait = policy.upAfter // a long stable run forgives earlier failures
        return decision(QualityDecision.Reason.HOLD)
    }

    private fun stepDown(budget: Long?): QualityDecision {
        good = 0
        val target = (budget ?: (bitrate * 0.7).toLong()).coerceAtMost((bitrate * 0.85).toLong()).toInt()
        val floor = policy.minBitrate(rung)
        if (target >= floor) {
            bitrate = target
            return decision(QualityDecision.Reason.BITRATE_DOWN)
        }
        if (index < policy.rungs.lastIndex) {
            // Escape straight to the best rung whose floor fits; a collapsed link must not take one step per pair.
            index = (index + 1..policy.rungs.lastIndex).firstOrNull { policy.minBitrate(policy.rungs[it]) <= target }
                ?: policy.rungs.lastIndex
            bitrate = maxOf(policy.minBitrate(rung), minOf(target, policy.maxBitrate(rung)))
            return decision(QualityDecision.Reason.STEP_DOWN)
        }
        bitrate = maxOf(policy.floorVideoBps, target)
        return decision(QualityDecision.Reason.FLOOR)
    }

    private fun reset() { bad = 0; good = 0; probation = 0 }

    private fun decision(reason: QualityDecision.Reason) =
        QualityDecision(rung, bitrate, policy.audioReserveBps, reason)
}
