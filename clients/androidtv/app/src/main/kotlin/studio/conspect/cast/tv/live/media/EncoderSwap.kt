package studio.conspect.cast.tv.live.media

/**
 * Make before break for a live size step (lead, #1070 rule 4): the next encoder is fed the same camera frames as the
 * current one, and takes over at its first keyframe, cut by MEDIA time so no frame is lost or sent twice:
 * - the next encoder's units before its first keyframe are dropped (nothing on the wire can decode them);
 * - a first keyframe at or before what already went out asks the next encoder for a fresh one (the old keeps going);
 * - from a usable keyframe K the next encoder's units wait in a short buffer while the old encoder still sends
 *   everything before K; the old encoder's first unit at or after K completes the hand-off (buffer flushed, old
 *   released, its later units dropped).
 * One stream on the wire at any time, in media order: choice, hand-off and publish run under one lock. The camera and
 * the ISO are not touched. Pure (encoders are a type parameter; tested with fakes).
 *
 * The publish closures run under the lock, so they must only hand the unit on: MoqPublisher.video does a non-blocking
 * MoqMediaProducer.writeFrame (it appends to the track's current group in memory; the network is drained elsewhere)
 * and counters. A publish must never block, wait for the network, or call back into this swap.
 *
 * The old encoder stalled (no unit for [stallMs] while the next one holds its key): the hand-off finishes then, not
 * after [maxBuffered] held units. A finished hand-off's [Handoff.gapUs] is the media time between the last old unit
 * and the first new one; more than one frame interval is frames missing, forced or not (the probe counts both).
 */
internal class EncoderSwap<E : Any>(
    private val release: (E) -> Unit,
    private val requestKey: (E) -> Unit,
    private val nowMs: () -> Long,
    private val maxBuffered: Int = 30,
    private val stallMs: Long = 300,
    private val onHandoff: (Handoff) -> Unit = {},
) {
    /** One finished hand-off: [overlapMs] from [begin] to the swap, [gapUs] the media time from the last old unit to
     *  the first new one (one frame interval means none was lost), [forced] when the old one never reached K. */
    data class Handoff(val overlapMs: Long, val gapUs: Long, val forced: Boolean)

    private val lock = Any()
    @Volatile var current: E? = null
        private set
    @Volatile var next: E? = null
        private set
    private var beganMs = 0L
    private var lastPts = Long.MIN_VALUE
    /** When the current encoder last gave a unit (its stall decides a forced hand-off). */
    private var lastCurrentMs = 0L
    private var cut: Long? = null
    private val held = ArrayList<Pair<Long, () -> Unit>>()
    @Volatile var lastHandoff: Handoff? = null
        private set
    /**
     * The next encoder so far (lead, run 51983225529: two grow-backs gave no keyframe in 2 s): units out, keyframes
     * out, keyframes refused because the old one had already sent past them, ms from [begin] to its first unit.
     */
    data class NextStats(val units: Int, val keys: Int, val covered: Int, val firstUnitMs: Long?)
    private var nUnits = 0; private var nKeys = 0; private var nCovered = 0; private var nFirstMs: Long? = null
    fun nextStats(): NextStats = synchronized(lock) { NextStats(nUnits, nKeys, nCovered, nFirstMs) }
    /** A hand-off is under way and its next encoder has no usable keyframe yet (the rig asks again). */
    val awaitingKey: Boolean get() = synchronized(lock) { next != null && cut == null }

    /**
     * The rig may ask [e] for a keyframe again (lead, on 902ba909): only while [e] is the next encoder of a hand-off
     * without a usable key. Once the hand-off is done [e] is current and this is false for good, so the running
     * encoder never gets extra keyframes from the hand-off's asking.
     */
    fun mayAskKey(e: E): Boolean = synchronized(lock) { next === e && cut == null }

    /** Hard set (start, stop, failure, AUDIO_ONLY, a codec that cannot run two instances): the others are released. */
    fun set(e: E?) {
        val gone = synchronized(lock) {
            val o = listOfNotNull(current, next).filter { it !== e }
            current = e; next = null; cut = null; held.clear(); if (e == null) lastPts = Long.MIN_VALUE
            o
        }
        gone.forEach(release)
    }

    /** Start feeding [e] alongside the current encoder; with none current it simply becomes current. */
    fun begin(e: E) {
        val dropped = synchronized(lock) {
            if (current == null) { current = e; null }
            else {
                val d = next; next = e; beganMs = nowMs(); lastCurrentMs = beganMs; cut = null; held.clear()
                nUnits = 0; nKeys = 0; nCovered = 0; nFirstMs = null
                d
            }
        }
        dropped?.let(release)
    }

    /** Who gets each camera frame: the current encoder, and the next while a hand-off is under way. */
    fun targets(): List<E> = synchronized(lock) { listOfNotNull(current, next) }

    /** [e]'s encoder thread, for each unit. Returns true when [publish] ran now or is held for the hand-off. */
    fun output(e: E, ptsUs: Long, key: Boolean, publish: () -> Unit): Boolean {
        var old: E? = null
        var askKey = false
        val out = synchronized(lock) {
            when {
                e === current -> {
                    lastCurrentMs = nowMs()
                    val k = cut
                    if (k != null && ptsUs >= k) { old = finish(forced = false); false }
                    else if (ptsUs > lastPts) { publish(); lastPts = ptsUs; true }
                    else false
                }
                e === next -> {
                    nUnits++; if (key) nKeys++
                    if (nFirstMs == null) nFirstMs = nowMs() - beganMs
                    if (cut == null) {
                        if (!key) false
                        else if (ptsUs <= lastPts) { askKey = true; nCovered++; false }
                        else {
                            cut = ptsUs; held += ptsUs to publish
                            if (nowMs() - lastCurrentMs >= stallMs) old = finish(forced = true)
                            true
                        }
                    } else {
                        held += ptsUs to publish
                        // The old encoder stopped giving units (stalled): the next one goes on without it.
                        if (held.size > maxBuffered || nowMs() - lastCurrentMs >= stallMs) old = finish(forced = true)
                        true
                    }
                }
                else -> false
            }
        }
        if (askKey) requestKey(e)
        old?.let { release(it); lastHandoff?.let(onHandoff) }
        return out
    }

    /** Under [lock]: the next encoder becomes current; its held units go out in order. Returns the old encoder. */
    private fun finish(forced: Boolean): E? {
        val n = next ?: return null
        val o = current
        val first = held.firstOrNull()?.first
        lastHandoff = Handoff(nowMs() - beganMs, if (first != null && lastPts != Long.MIN_VALUE) first - lastPts else 0, forced)
        for ((pts, p) in held) if (pts > lastPts) { p(); lastPts = pts }
        held.clear(); cut = null
        current = n; next = null
        return o
    }

    /**
     * The hand-off is over its time ([pendingMs]): with a keyframe already held it is completed (forced); otherwise
     * the next encoder is dropped and the current one goes on (lead: the working encoder is never stopped before its
     * replacement gave a usable keyframe). Returns true when the hand-off completed.
     */
    fun settle(): Boolean {
        var gone: E? = null
        var done = false
        synchronized(lock) {
            val n = next ?: return false
            gone = if (cut != null) finish(forced = true).also { done = true } else { next = null; held.clear(); n }
        }
        gone?.let(release)
        if (done) lastHandoff?.let(onHandoff)
        return done
    }

    /** The next encoder failed: drop it, the current one goes on (nothing of it was sent). */
    fun dropNext(e: E) {
        val gone = synchronized(lock) { if (next === e) { next = null; cut = null; held.clear(); e } else null }
        gone?.let(release)
    }

    /** Ms since the hand-off began, or null when none is under way. */
    fun pendingMs(): Long? = synchronized(lock) { if (next != null) nowMs() - beganMs else null }
}
