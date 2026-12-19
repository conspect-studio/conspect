package studio.conspect.cast.tv.link

// Offline model only. Not a wire format, grant verifier, LinkMachine replacement or capture authority.
internal data class SourceBinding(
    val session: String, val proof: String, val tenant: String, val device: String,
    val instance: String, val objectId: String, val grant: String, val grantEpoch: String,
    val destination: String, val destinationRevision: String, val revokeGeneration: String,
    val operation: String, val cameraResource: String, val micResource: String,
) {
    fun valid() = operation == "publish" && cameraResource != micResource && listOf(
        session, proof, tenant, device, instance, objectId, grant, grantEpoch, destination,
        destinationRevision, revokeGeneration, cameraResource, micResource,
    ).none { it.isBlank() }
}

internal enum class SourceTrack { CAMERA, MIC }
internal enum class SourceDecision { IGNORED, DENIED, ACCEPTED, STOPPED }
internal data class TrackChoice(val right: Boolean, val consent: Boolean) {
    val permitted get() = right && consent
}

/** One local review. A new review needs a new session identity and a fresh machine.
 * Deliberately no method for pairing, broker success, reconnect or remote start. */
internal class SourceConsent {
    private enum class State { CLOSED, READY, ACTIVE }
    private val states = SourceTrack.entries.associateWith { State.CLOSED }.toMutableMap()
    private var binding: SourceBinding? = null
    private var ended = false

    fun approveLocal(key: SourceBinding, camera: TrackChoice, mic: TrackChoice): SourceDecision {
        if (ended || binding != null || !key.valid()) return SourceDecision.DENIED
        binding = key
        if (camera.permitted) states[SourceTrack.CAMERA] = State.READY
        if (mic.permitted) states[SourceTrack.MIC] = State.READY
        return SourceDecision.ACCEPTED
    }

    fun startLocal(key: SourceBinding, track: SourceTrack, now: TrackChoice) =
        evaluate(key, track, now, State.READY)

    fun callback(key: SourceBinding, track: SourceTrack, now: TrackChoice) =
        evaluate(key, track, now, State.ACTIVE)

    private fun evaluate(key: SourceBinding, track: SourceTrack, now: TrackChoice, required: State): SourceDecision {
        if (ended || key != binding) return SourceDecision.DENIED
        if (!now.permitted) {
            if (states[track] == State.ACTIVE) states[track] = State.CLOSED
            return SourceDecision.DENIED
        }
        if (states[track] != required) return SourceDecision.DENIED
        states[track] = State.ACTIVE
        return SourceDecision.ACCEPTED
    }

    fun stop(key: SourceBinding, track: SourceTrack): SourceDecision {
        if (key != binding) return SourceDecision.DENIED
        states[track] = State.CLOSED
        return SourceDecision.STOPPED
    }

    fun end(key: SourceBinding): SourceDecision {
        if (key != binding) return SourceDecision.DENIED
        stopAllLocal()
        return SourceDecision.STOPPED
    }

    fun stopAllLocal() {
        ended = true
        for (track in SourceTrack.entries) states[track] = State.CLOSED
    }
}
