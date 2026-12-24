package studio.conspect.cast.tv.live.media

/**
 * Decides which received frames reach the decoders when two MoQ sessions overlap during a lease renewal
 * (make-before-break, as web/src/preview/moqPlayback.ts). The engine re-stamps every output from its tick counter,
 * so both sessions carry the same media timeline; the decoders and the clock are kept, only the source changes.
 *
 * Switch rule: the pending feed takes over at its first video keyframe later than the last video frame already fed
 * (or, for an audio-only return, its first audio frame later than the last audio fed). After the switch the old
 * feed's frames are ignored and the owner may close it ([switched] reports the old feed id once).
 * Not thread-safe: used from the one thread that feeds the decoders.
 */
internal class FeedGate(private val hasVideo: Boolean) {
    var active = NONE
        private set
    var pending = NONE
        private set
    private var lastVideoUs = Long.MIN_VALUE
    private var lastAudioUs = Long.MIN_VALUE
    private var retired = NONE
    /** True until the active feed delivered a keyframe since start or [resync]. */
    var needKeyframe = true
        private set

    fun begin(feed: Int) { check(active == NONE); active = feed }
    fun offer(feed: Int) { check(active != NONE && feed != active); pending = feed }
    /** The pending feed failed: forget it; the active one keeps playing. */
    fun dropPending(feed: Int) { if (pending == feed) pending = NONE }
    /** Decoder flushed (backlog, error): wait for the next keyframe of the active feed. */
    fun resync() { needKeyframe = true; videoOnly = false; lastVideoUs = Long.MIN_VALUE; lastAudioUs = Long.MIN_VALUE }

    /** The video decoder was rebuilt: wait for the next keyframe, but sound goes on (it drives the clock). */
    fun resyncVideo() { needKeyframe = true; videoOnly = true }
    private var videoOnly = false

    /** The old feed id once after a switch, else null. */
    fun switched(): Int? = retired.takeIf { it != NONE }?.also { retired = NONE }

    fun admitVideo(feed: Int, ptsUs: Long, key: Boolean): Boolean {
        if (feed == pending && key && ptsUs > lastVideoUs) switchTo(feed)
        if (feed != active) return false
        if (needKeyframe) { if (!key) return false; needKeyframe = false; videoOnly = false }
        if (ptsUs <= lastVideoUs) return false
        lastVideoUs = ptsUs
        return true
    }

    fun admitAudio(feed: Int, ptsUs: Long): Boolean {
        if (!hasVideo && feed == pending && ptsUs > lastAudioUs) switchTo(feed)
        if (feed != active) return false
        if (hasVideo && needKeyframe && !videoOnly) return false // start audio with the picture, not before it
        if (ptsUs <= lastAudioUs) return false
        lastAudioUs = ptsUs
        return true
    }

    private fun switchTo(feed: Int) {
        retired = active
        active = feed
        pending = NONE
    }

    companion object { const val NONE = -1 }
}
