package studio.conspect.cast.tv.live.media

/**
 * Decides which received frames reach the decoders when two MoQ sessions overlap during a lease renewal
 * (make-before-break). The engine re-stamps every output from its tick counter, so both sessions carry the same media
 * timeline; the decoders and the clock are kept, only the source changes.
 *
 * Sound and picture switch separately, each at its own matching point (lead, #1070):
 * - Picture: at the pending feed's first keyframe later than the last picture fed.
 * - Sound: at the pending feed's first unit that follows the last unit played by one unit duration (no repeat, no
 *   skip). Pending units already played by the old feed are dropped. Pending units AHEAD of the old feed are held in
 *   a bounded buffer while the old feed keeps playing; once the old feed reaches them, the sound continues from the
 *   buffer. Sound never waits for the new feed's keyframe.
 * - When both have switched, the old feed is retired ([switched] reports it once).
 * - [forceSwitch]: the old feed ended before the two overlapped (its lease ran out). The buffer plays from its head;
 *   the jump is counted in [renewalGapUs] as a renewal failure, never left to look like an underrun.
 * Not thread-safe: the owner serialises calls.
 */
internal class FeedGate(private var hasVideo: Boolean, private val hasAudio: Boolean = true, private val bufferUs: Long = 3_000_000) {
    var active = NONE
        private set
    var pending = NONE
        private set
    private var videoFeed = NONE
    private var audioFeed = NONE
    private var lastVideoUs = Long.MIN_VALUE
    private var lastAudioUs = Long.MIN_VALUE
    private var retired = NONE
    /** Unit duration learned from the active sound (AAC 1024 samples at 48 kHz until measured). */
    private var auUs = 21_333L
    private val held = ArrayDeque<Pair<Long, Any?>>()
    /** True until the active feed delivered a keyframe since start or [resync]. */
    var needKeyframe = true
        private set
    private var videoOnly = false

    /** Sound splices at a matching point (0 gap), and forced ones with the media time skipped (µs). */
    var audioSplices = 0
        private set
    var forcedSwitches = 0
        private set
    var renewalGapUs = 0L
        private set

    fun begin(feed: Int) { check(active == NONE); active = feed; videoFeed = feed; audioFeed = feed }
    fun offer(feed: Int) { check(active != NONE && feed != active); pending = feed; held.clear() }
    /** The pending feed failed: forget it (and anything it switched); the active one keeps playing. */
    fun dropPending(feed: Int) {
        if (pending != feed) return
        pending = NONE; held.clear()
        if (videoFeed == feed) { videoFeed = active; needKeyframe = true; videoOnly = true }
        if (audioFeed == feed) audioFeed = active
    }
    /** Decoder flushed (backlog, error): wait for the next keyframe of the active feed. */
    fun resync() { needKeyframe = true; videoOnly = false; lastVideoUs = Long.MIN_VALUE; lastAudioUs = Long.MIN_VALUE; held.clear() }

    /** The video decoder was rebuilt: wait for the next keyframe, but sound goes on (it drives the clock). */
    fun resyncVideo() { needKeyframe = true; videoOnly = true }

    /** Surface changes never flush sound. Consume [switched] after detaching during renewal. */
    fun setVideoExpected(expected: Boolean) {
        if (expected == hasVideo) return
        hasVideo = expected
        if (expected) {
            videoFeed = active
            lastVideoUs = Long.MIN_VALUE
            resyncVideo()
        } else maybeRetire()
    }

    /** The old feed id once after a switch, else null. */
    fun switched(): Int? = retired.takeIf { it != NONE }?.also { retired = NONE }

    fun admitVideo(feed: Int, ptsUs: Long, key: Boolean): Boolean {
        if (!hasVideo) return false
        if (feed == pending && videoFeed != pending && key && ptsUs > lastVideoUs) {
            videoFeed = pending; needKeyframe = false; videoOnly = false; maybeRetire()
        }
        if (feed != videoFeed) return false
        if (needKeyframe) { if (!key) return false; needKeyframe = false; videoOnly = false }
        if (ptsUs <= lastVideoUs) return false
        lastVideoUs = ptsUs
        return true
    }

    /** Boolean form for a caller with nothing to buffer (tests, an audio unit that carries no payload). */
    fun admitAudio(feed: Int, ptsUs: Long): Boolean = audio(feed, ptsUs, null).isNotEmpty()

    /**
     * One received sound unit. Returns the units to feed now, in order (possibly held ones after it); empty = not
     * fed (a duplicate, another feed's, or held for later).
     */
    fun audio(feed: Int, ptsUs: Long, unit: Any?): List<Any?> {
        if (hasVideo && needKeyframe && !videoOnly && audioFeed == active && feed == active) return emptyList() // start with the picture
        if (feed == pending && audioFeed != pending) {
            if (lastAudioUs != Long.MIN_VALUE && ptsUs <= lastAudioUs) return emptyList() // already heard from the old feed
            if (held.isEmpty() && (lastAudioUs == Long.MIN_VALUE || matches(ptsUs))) {
                audioFeed = pending; audioSplices++; accept(ptsUs); maybeRetire()
                return listOf(unit)
            }
            if (held.isEmpty() || ptsUs > held.last().first) held.addLast(ptsUs to unit)
            while (held.size > 1 && held.last().first - held.first().first > bufferUs) held.removeFirst()
            return emptyList()
        }
        if (feed != audioFeed) return emptyList()
        if (ptsUs <= lastAudioUs) return emptyList()
        accept(ptsUs)
        if (held.isEmpty()) return listOf(unit)
        // The old feed caught up with what the new one sent ahead: continue from the buffer at the matching unit.
        while (held.isNotEmpty() && held.first().first <= lastAudioUs) held.removeFirst()
        if (held.isEmpty() || !matches(held.first().first)) return listOf(unit)
        audioFeed = pending; audioSplices++
        val out = ArrayList<Any?>(held.size + 1).apply { add(unit) }
        while (held.isNotEmpty()) { val (p, u) = held.removeFirst(); accept(p); out += u }
        maybeRetire()
        return out
    }

    /**
     * The old feed is gone before the two overlapped: switch everything to the pending feed now. Returns the held
     * sound to feed; the media time jumped over is added to [renewalGapUs].
     */
    fun forceSwitch(): List<Any?> {
        if (pending == NONE) return emptyList()
        forcedSwitches++
        val out = ArrayList<Any?>()
        if (audioFeed != pending) {
            audioFeed = pending
            held.firstOrNull()?.let { (p, _) -> if (lastAudioUs != Long.MIN_VALUE) renewalGapUs += maxOf(0L, p - lastAudioUs - auUs) }
            while (held.isNotEmpty()) { val (p, u) = held.removeFirst(); accept(p); out += u }
        }
        if (videoFeed != pending) { videoFeed = pending; needKeyframe = true; videoOnly = true }
        maybeRetire()
        return out
    }

    private fun matches(ptsUs: Long) = ptsUs - lastAudioUs <= auUs + auUs / 2

    private fun accept(ptsUs: Long) {
        if (lastAudioUs != Long.MIN_VALUE) {
            val d = ptsUs - lastAudioUs
            if (d in 1_000..100_000) auUs = d
        }
        lastAudioUs = ptsUs
    }

    private fun maybeRetire() {
        if (pending == NONE || (hasAudio && audioFeed != pending) || (hasVideo && videoFeed != pending)) return
        retired = active; active = pending; pending = NONE; held.clear()
    }

    companion object { const val NONE = -1 }
}
