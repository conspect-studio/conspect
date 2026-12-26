package studio.conspect.cast.tv.live.media

/**
 * Holds one encoder stream at its configured rate whatever the camera gives (lead, #1070, #1156: the frame rate is
 * never lowered). One pacer per stream, on that stream's render thread. It is pure: times are nanoseconds in the
 * camera's timestamp clock (BOOTTIME for REALTIME sources, else MONOTONIC), passed in.
 *
 * Output slots at the configured period P:
 * - A camera frame takes the next open slot when it is within 0.75 P of that slot's time, early or late. A frame
 *   further late closes the slot before it with a repeat, and the next slot is tried. A frame further early than
 *   the next slot is not shown: it is counted as superseded (a camera faster than the rate).
 * - A slot nobody filled by its time + 0.75 P + the measured arrival latency is closed by [tick] with a repeat of
 *   the last picture.
 * - Exactly one picture per slot, so the output has the configured rate.
 * Output times are the slots' times, evenly spaced. The slot clock follows the camera's phase so that the pictures
 * stay close to their capture times (A/V). Each slot may move by at most [SLEW] of P against the even spacing:
 * 0.6 % (200 us at 30 fps) once locked, while the camera's measured period is within 0.6 % of P. Lead: phones
 * that report 30 deliver 29.9 to 30.1, and the lock follows them with no repeat and no loss; the output rate is
 * then the camera's, within 0.6 % of the configured one, so 29.97 is followed too. A camera further off (25, 60)
 * leaves the slots at the configured rate, moving 200 ppm at most: repeats or superseded frames, counted. While pulling in (the first
 * [PULL_IN] slots, and after a gap of 3 or more repeats) the limit is 2 % of P; the largest picture offset then is
 * still within 0.75 P (25 ms at 30 fps), tested.
 * Stated limits: a shown picture's output time is within 0.75 P of its capture time (25 ms at 30 fps), and the
 * mean offset goes to 0 as the slot clock locks.
 */
class FramePacer(val fps: Int) {
    sealed class Out { abstract val ptsNs: Long }
    /** Draw camera frame [id] at [ptsNs]. */
    data class Show(override val ptsNs: Long, val id: Long, val captureNs: Long) : Out()
    /** Draw the last picture again at [ptsNs]. */
    data class Repeat(override val ptsNs: Long) : Out()

    val periodNs: Double = 1e9 / fps
    private val window = 0.75 * periodNs
    private var slotT = Double.NaN
    private var pullIn = PULL_IN
    private var emptyRun = 0
    private var latencyNs = 0.0
    private var shownAny = false
    private val captures = LongArray(PERIOD_WINDOW)
    private var captureCount = 0L

    var shown = 0L; private set
    var repeats = 0L; private set
    /** Camera frames not shown because a newer one took the slot: expected for a faster camera, 0 at 30 on air. */
    var superseded = 0L; private set

    companion object {
        const val SLEW = 0.006
        const val FAR_SLEW = 200e-6
        /** Capture times kept for the camera's period: 256 frames, about 8.5 s at 30. */
        const val PERIOD_WINDOW = 256
        /** The period estimate's error bound comes from up to ±10 ms capture jitter at each end of the window. */
        const val JITTER_NS = 20_000_000.0
        const val PULL_IN_SLEW = 0.02
        const val PULL_IN = 30
        const val GAIN = 0.1
        const val MARGIN_NS = 5_000_000.0
        const val LATENCY_DECAY = 0.999
    }

    /** A camera frame captured at [captureNs] reached this stream at [arrivalNs]. Returns what to draw, in order. */
    fun onFrame(id: Long, captureNs: Long, arrivalNs: Long): List<Out> {
        latencyNs = maxOf((arrivalNs - captureNs).toDouble(), latencyNs * LATENCY_DECAY)
        val out = ArrayList<Out>(1)
        val ts = captureNs.toDouble()
        captures[(captureCount % PERIOD_WINDOW).toInt()] = captureNs; captureCount++
        if (slotT.isNaN()) slotT = ts
        while (ts - slotT > window) out += repeat()
        if (ts - slotT < -window) { superseded++; return out }
        val e = ts - slotT
        out += Show(slotT.toLong(), id, captureNs); shown++; shownAny = true
        if (emptyRun >= 3) { pullIn = PULL_IN; captures[0] = captureNs; captureCount = 1 }
        emptyRun = 0
        val near = cameraNearRate()
        // A frame more than half a period before its slot: the slot clock lags a camera that came back up to rate
        // (lead: 25 -> 30 after dim light). It catches up at the pull-in slew. A slow camera never gives this: after
        // a repeat the error is above -0.25 P.
        val catchUp = e < -0.5 * periodNs
        val slew = (if (pullIn > 0 || catchUp) PULL_IN_SLEW else if (near) SLEW else FAR_SLEW) * periodNs
        if (pullIn > 0) pullIn--
        slotT += periodNs + (GAIN * e).coerceIn(-slew, slew)
        return out
    }

    /** The render thread's clock tick (at least every few ms): repeats for slots nobody filled in time. */
    fun tick(nowNs: Long): List<Out> {
        if (slotT.isNaN() || !shownAny) return emptyList()
        val out = ArrayList<Out>()
        while (nowNs > slotT + window + latencyNs + MARGIN_NS) out += repeat()
        return out
    }

    /** When the next [tick] could close a slot: the render thread may sleep until then. */
    fun nextDueNs(): Long? = if (slotT.isNaN() || !shownAny) null else (slotT + window + latencyNs + MARGIN_NS).toLong() + 1

    /**
     * The camera runs within [SLEW] of the configured rate (29.82 to 30.18 at 30), measured over up to the last
     * [PERIOD_WINDOW] frames, allowing the estimate's jitter error. Gaps reset the measurement (pull-in again).
     */
    private fun cameraNearRate(): Boolean {
        val n = minOf(captureCount, PERIOD_WINDOW.toLong()).toInt() - 1
        if (n < 8) return false
        val newest = captures[((captureCount - 1) % PERIOD_WINDOW).toInt()]
        val oldest = captures[((captureCount - 1 - n) % PERIOD_WINDOW).toInt()]
        val est = (newest - oldest).toDouble() / n
        return kotlin.math.abs(est - periodNs) <= SLEW * periodNs + JITTER_NS / n
    }

    private fun repeat(): Repeat {
        val r = Repeat(slotT.toLong()); repeats++; emptyRun++
        slotT += periodNs
        return r
    }
}
