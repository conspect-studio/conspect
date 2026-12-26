package studio.conspect.cast.tv.live.session

/**
 * What the person reads when sending is held for a person's decision (lead, #1070): each of the nine reasons in its
 * own plain words, on screen and in the away alert. A hold never ends the broadcast and never stops the recording:
 * only the person's own stop does. Pure.
 */
internal object PersonWords {
    fun reason(r: PersonReason): String = when (r) {
        PersonReason.TAKEN_OVER -> "Another device took over this source"
        PersonReason.OPERATOR_ENDED -> "The studio ended your session"
        PersonReason.MEMBER_REMOVED -> "You were removed from this organisation"
        PersonReason.ROLE_CHANGED -> "Your role no longer allows sending"
        PersonReason.ENGINE_UNLINKED -> "This studio is no longer linked to your organisation"
        PersonReason.USER_STOPPED -> "You stopped sending from another device"
        PersonReason.ORGANISATION_ENDED -> "Your organisation's access has ended"
        PersonReason.ACCOUNT_ENDED -> "Your account has ended"
        PersonReason.REVOKED -> "This phone's access was withdrawn"
    }

    /** The live screen line, e.g. "The studio ended your session · sending paused · still recording". */
    fun line(r: PersonReason, recording: Boolean): String =
        reason(r) + " · sending paused" + (if (recording) " · still recording" else "") + " · Stop ends the broadcast"

    /** A lease refused because another installation holds the source (moq-ingest 409 Conflict): retried, no takeover. */
    const val OTHER_DEVICE = "This source is live from another device · trying again"
}
