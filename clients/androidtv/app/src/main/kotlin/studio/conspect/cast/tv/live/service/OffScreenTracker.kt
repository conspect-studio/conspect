package studio.conspect.cast.tv.live.service

/**
 * Which transitions get their own alert while the user is away from the app (board r4-28), pure and tested. The
 * service feeds it once a second; it returns the alerts to post. While the app is on screen nothing alerts: the
 * screen itself shows the state. A short blip (under [NOT_SENDING_GRACE_MS]) never alerts, and "on air again" is
 * only said after a "not sending" was said. The longest silence while away is kept for the next screen visit
 * ("Not sending for 4 min while you were away").
 */
internal class OffScreenTracker {
    companion object {
        const val NOT_SENDING_GRACE_MS = 5_000L
        /** Gaps shorter than this are not worth a note on return. */
        const val AWAY_NOTE_MIN_MS = 60_000L
    }

    private var visible = true
    private var lastSending: Boolean? = null
    private var notSendingSinceMs: Long? = null
    private var saidNotSending = false
    private var inCall = false
    private var lowered = false
    private var awayGapMs = 0L

    /** Seconds since media last reached the engine, while it is not reaching it now (0 when sending). */
    fun notSendingS(nowMs: Long): Long = notSendingSinceMs?.let { (nowMs - it) / 1000 } ?: 0

    /** The longest time not sending while away, once it is worth a note; read and cleared when the app comes back. */
    fun takeAwayNoteMs(): Long? = awayGapMs.takeIf { it >= AWAY_NOTE_MIN_MS }.also { awayGapMs = 0 }

    fun visibility(onScreen: Boolean, live: Boolean): List<OffScreenEvent> {
        val was = visible
        visible = onScreen
        return if (was && shouldAlertLeft(live)) listOf(OffScreenEvent.LEFT_WHILE_LIVE) else emptyList()
    }

    /** Stop live can occur during the delay even though the service continues to record ISO. */
    fun shouldAlertLeft(live: Boolean): Boolean = !visible && live

    /**
     * [sending] = the engine confirms media now; [lowered] = the device governor stepped quality down; [live] false =
     * the user stopped live (the ISO may continue), so not sending is no loss.
     */
    fun tick(nowMs: Long, sending: Boolean, inCall: Boolean, lowered: Boolean, live: Boolean = true): List<OffScreenEvent> {
        val out = ArrayList<OffScreenEvent>()
        if (!live) {
            notSendingSinceMs = null
            saidNotSending = false
            lastSending = null
        } else if (sending) {
            notSendingSinceMs?.let { since -> if (!visible) awayGapMs = maxOf(awayGapMs, nowMs - since) }
            notSendingSinceMs = null
            if (saidNotSending) { saidNotSending = false; if (!visible) out += OffScreenEvent.RESTORED }
        } else {
            val since = notSendingSinceMs ?: nowMs.also { notSendingSinceMs = it }
            if (!visible) awayGapMs = maxOf(awayGapMs, nowMs - since)
            // Only a confirmed start of sending is lost; never alert before the first "sending".
            if (lastSending != null && !saidNotSending && nowMs - since >= NOT_SENDING_GRACE_MS) {
                saidNotSending = true
                if (!visible) out += OffScreenEvent.NOT_SENDING
            }
        }
        if (live && sending) lastSending = true else if (lastSending == true) lastSending = false
        if (inCall != this.inCall) {
            this.inCall = inCall
            if (!visible) out += if (inCall) OffScreenEvent.MIC_TAKEN else OffScreenEvent.MIC_BACK
        }
        if (lowered != this.lowered) {
            this.lowered = lowered
            if (lowered && !visible) out += OffScreenEvent.QUALITY_LOWERED
        }
        return out
    }
}
