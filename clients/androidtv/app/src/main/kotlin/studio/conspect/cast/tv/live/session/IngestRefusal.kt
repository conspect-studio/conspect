package studio.conspect.cast.tv.live.session

/**
 * moq-ingest's named publish refusals (crates/multiview-moq/src/ingest.rs `Refusal::as_str`, at 9b103427), each with
 * what the app does about it (lead, #1070). Ingest closes 422 with end_reason "refused" and the name in the status
 * `refusal` field; size and rate are refused only on the first catalog (later they degrade).
 */
internal enum class IngestRefusal(val wire: String, val action: Action) {
    RESOLUTION_TOO_HIGH("resolution_too_high", Action.SMALLER),
    /** Refused only at hostile magnitudes; a smaller picture makes smaller frames. */
    FRAME_TOO_LARGE("frame_too_large", Action.SMALLER),
    FRAME_RATE_TOO_HIGH("frame_rate_too_high", Action.RATE),
    UNSUPPORTED_CODEC("unsupported_codec", Action.FORMAT),
    BAD_CATALOG("bad_catalog", Action.FORMAT),
    WRONG_NAMESPACE("wrong_namespace", Action.FORMAT),
    UNGRANTED_TRACK("ungranted_track", Action.FORMAT),
    /** A name this app does not know: never a step down. */
    UNKNOWN("unknown", Action.FORMAT);

    enum class Action {
        /** The next smaller size at the full rate. */
        SMALLER,
        /** The highest accepted rate not below the programme's; never slower than that (#1156). */
        RATE,
        /** No step down: the other format once if there is one, else retry at the same quality with backoff. */
        FORMAT,
    }

    companion object {
        fun of(wire: String?): IngestRefusal? = wire?.let { w -> entries.firstOrNull { it.wire == w } ?: UNKNOWN }
    }
}
