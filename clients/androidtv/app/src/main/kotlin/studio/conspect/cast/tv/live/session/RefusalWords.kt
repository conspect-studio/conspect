package studio.conspect.cast.tv.live.session

/**
 * What the person reads when the studio refuses part of the broadcast (lead, #1070: never sound only without saying
 * so). Plain words, no codes. Pure.
 */
internal object RefusalWords {
    fun reason(r: IngestRefusal?): String = when (r) {
        IngestRefusal.RESOLUTION_TOO_HIGH -> "picture too large for this studio"
        IngestRefusal.FRAME_TOO_LARGE -> "pictures too large for this studio"
        IngestRefusal.FRAME_RATE_TOO_HIGH -> "frame rate too high for this studio"
        IngestRefusal.UNSUPPORTED_CODEC -> "format not accepted"
        IngestRefusal.BAD_CATALOG -> "stream description not accepted"
        IngestRefusal.UNGRANTED_TRACK -> "not allowed for this source"
        IngestRefusal.WRONG_NAMESPACE -> "sent to the wrong source"
        IngestRefusal.UNKNOWN, null -> "not accepted"
    }

    /** The live screen line, e.g. "Studio refused the picture · sound only · trying again · format not accepted". */
    fun line(n: Notice.Refused): String = when (n.part) {
        RefusedPart.PICTURE -> "Studio refused the picture · sound only · trying again · " + reason(n.reason)
        RefusedPart.SOUND -> "Studio refused the sound · picture only · trying again · " + reason(n.reason)
    }
}
