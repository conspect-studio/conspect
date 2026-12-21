package studio.conspect.cast.tv.link

/** Operator preconditions only. These local observations cannot attest a device. */
internal data class LabKeyConditions(
    val explicit: Boolean, val debug: Boolean, val api36: Boolean, val arm64: Boolean,
    val nonEmulated: Boolean, val airplane: Boolean, val disconnected: Boolean,
    val cameraDenied: Boolean, val micDenied: Boolean,
) {
    fun permitsProbe() = explicit && debug && api36 && arm64 && nonEmulated && airplane &&
        disconnected && cameraDenied && micDenied

    fun hardwareReported(level: String) = permitsProbe() && (level == "tee" || level == "strongbox")
}
