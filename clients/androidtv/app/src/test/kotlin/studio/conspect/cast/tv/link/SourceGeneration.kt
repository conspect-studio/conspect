package studio.conspect.cast.tv.link

import studio.conspect.cast.tv.link.SourceDecision.*

/** Web #773 comparison only. One synthetic lineage, starting at gen_1. The feed's
 * trust flag is test input, never a credential, wire field or authorization path. */
internal class SourceGeneration(private val lineage: SourceBinding) {
    private var generation = 1L
    private var uncertain = false
    private var current: SourceConsent? = null
    private val history = mutableSetOf<String>()
    private val sessionId = Regex("[a-z0-9_-]{1,48}")

    fun approveLocal(key: SourceBinding, camera: TrackChoice, mic: TrackChoice): SourceDecision {
        if (uncertain || current != null || key.session in history || !sessionId.matches(key.session)) return DENIED
        if (key != lineage.copy(session = key.session, revokeGeneration = "gen_$generation")) return DENIED
        val consent = SourceConsent()
        val result = consent.approveLocal(key, camera, mic)
        if (result == ACCEPTED) {
            current = consent
            history.add(key.session)
        }
        return result
    }

    // Only a feed event retires an entire generation. A stale control must not
    // invalidate the new session; SourceConsent checks all fields before mutation.
    fun advance(next: Long, trusted: Boolean): SourceDecision {
        if (uncertain || !trusted || next != generation + 1 || next > 9_007_199_254_740_991L) {
            unresolved()
            return DENIED
        }
        generation = next
        return retire()
    }

    fun unresolved(): SourceDecision {
        uncertain = true
        return retire()
    }

    private fun retire(): SourceDecision {
        current?.stopAllLocal()
        current = null
        return STOPPED
    }

    fun startLocal(key: SourceBinding, track: SourceTrack, choice: TrackChoice) =
        current?.startLocal(key, track, choice) ?: DENIED
    fun callback(key: SourceBinding, track: SourceTrack, choice: TrackChoice) =
        current?.callback(key, track, choice) ?: DENIED
    fun stop(key: SourceBinding, track: SourceTrack) = current?.stop(key, track) ?: DENIED
    fun revokeSession(key: SourceBinding) = current?.end(key) ?: DENIED
}
