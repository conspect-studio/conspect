package studio.conspect.cast.tv.live.session

/**
 * Transport ladder and failure handling for one media leg (#1070, ADR-0107): MoQ first, then WebRTC, never frames.
 * Pure decisions; the legs report what happened and do what they are told.
 */
internal enum class Transport(val label: String) { MOQ("MoQ"), WEBRTC("WebRTC") }

/** Why a leg failed. Classified from HTTP status / problem type and from the MoQ exception kind. */
internal sealed class LegFailure {
    /** 401/403, or a MoQ Unauthorized/Forbidden close. New credentials needed first; never a fallback. */
    data class Auth(val status: Int) : LegFailure()
    /** 409 another publisher is live / 503 moq-capacity. Not a transport problem: no fallback. */
    data class Capacity(val status: Int) : LegFailure()
    /** The engine refused our codec or catalog, or the device cannot decode what it sends. No fallback. */
    data class Codec(val detail: String) : LegFailure()
    /** Another device took over this publish object (MoQ close 409 / end_reason taken_over). Not redialled on its
     *  own (that would fight the other device): held until the user takes it back or stops. */
    data object TakenOver : LegFailure()
    /** 410 session-ended, or the session's endsAt passed. Reconnect through the backend. */
    data object SessionEnded : LegFailure()
    /** 404 not a MoQ source / 503 moq-unavailable / no attachment: MoQ is not offered here. Fallback allowed. */
    data class Unavailable(val status: Int) : LegFailure()
    /** QUIC could not connect, timed out, or the transport dropped. Retry; fallback only if MoQ never worked. */
    data class Network(val detail: String) : LegFailure()
    /** The MoQ relay refused the ticket (Unauthorized/Forbidden at dial or mid-session): it expired or was revoked
     *  with its lease. Network class: a fresh lease from the session and a redial, never a hold. Only an Auth from
     *  the session's own endpoints (lease POST, status) means the session itself was refused. */
    data class TicketRejected(val status: Int) : LegFailure()
    /** No media for too long while connected. Treated like a drop. */
    data object Stalled : LegFailure()

    /** Not fixed by redialling the same thing: the leg is held until the owner resolves it. Never an end. */
    val permanent: Boolean get() = this is Auth || this is Capacity || this is Codec || this is SessionEnded || this is TakenOver

    companion object {
        /** HTTP status of an engine exchange call (ticket/lease/WHIP/WHEP/session). */
        fun fromHttp(status: Int, problemType: String? = null): LegFailure = when {
            status == 401 || status == 403 -> Auth(status)
            status == 410 -> SessionEnded
            status == 409 -> Capacity(status)
            status == 503 && problemType?.contains("capacity") == true -> Capacity(status)
            status == 404 || status == 503 || status == 501 -> Unavailable(status)
            status == 415 || status == 422 -> Codec("http $status")
            else -> Network(if (status == 0) "no response" else "http $status")
        }
    }
}

internal sealed class Next {
    data class Retry(val transport: Transport, val delayMs: Long, val attempt: Int) : Next()
    /** Not retryable as is: new credentials, a new engine session, another encoding or the user's choice first. */
    data class Hold(val failure: LegFailure) : Next()
}

/**
 * One policy per leg (publish or play) per engine session. [allowed] is the ordered attachment list from the
 * connect response: a transport the engine did not offer is never tried.
 *
 * Owner decision (#1070): nothing ends a broadcast except the user's explicit stop or a flat battery. So there is no
 * attempt limit: network-class failures redial for ever with the delay capped at the last [backoffMs] step, and a
 * failure that a redial cannot fix becomes [Next.Hold] (never an end), which the owner resolves and then resumes.
 */
internal class TransportPolicy(
    private val allowed: List<Transport>,
    private val moqAttemptsBeforeFallback: Int = 2,
    private val backoffMs: LongArray = longArrayOf(500, 1_000, 2_000, 4_000, 8_000),
) {
    init { require(allowed.isNotEmpty() && allowed.distinct() == allowed) }

    var current: Transport = allowed.first()
        private set
    /** True once the current transport carried media at least once in this session. */
    private var worked = false
    private var attempts = 0

    /** The leg started carrying media (first frame decoded, or publisher accepted and first frame written). */
    fun succeeded() { worked = true; attempts = 0 }

    /** After a hold is resolved (new credentials, new session, new encoding): start the backoff again. */
    fun resumed() { attempts = 0 }

    fun failed(f: LegFailure): Next {
        if (f.permanent) return Next.Hold(f)
        attempts++
        val canFallBack = current == Transport.MOQ && Transport.WEBRTC in allowed && !worked
        val fallback = canFallBack && (f is LegFailure.Unavailable || attempts >= moqAttemptsBeforeFallback)
        if (fallback) {
            current = Transport.WEBRTC
            attempts = 0
            return Next.Retry(current, 0, 1)
        }
        return Next.Retry(current, backoffMs[minOf(attempts - 1, backoffMs.lastIndex)], attempts)
    }
}

/**
 * Lease timing, mirroring the web player (web/src/preview/moqPlayback.ts): the next playback lease is acquired
 * [leadMs] before the deadline (capped at 40 % of the lifetime), and a lease is stopped [marginMs] before its
 * deadline (capped at 10 %) if no replacement made it. The deadline counts from when the request STARTED, so clock
 * skew and slow responses never extend authorisation.
 */
internal data class LeaseTimer(val requestStartedMs: Long, val expiresInMs: Long,
    val leadMs: Long = 8_000, val marginMs: Long = 5_000, val minWindowMs: Long = 1_500) {
    init { require(expiresInMs in 1..2_147_483_647L) { "invalid lease expiry" } }
    val deadlineMs: Long get() = requestStartedMs + expiresInMs
    val renewAtMs: Long get() = deadlineMs - minOf(leadMs, expiresInMs * 4 / 10)
    val stopAtMs: Long get() = deadlineMs - minOf(marginMs, expiresInMs / 10)
    /** A renewal attempt may start only with at least [minWindowMs] left. */
    fun canRenew(nowMs: Long): Boolean = stopAtMs - nowMs >= minWindowMs
    fun retryRenewAt(nowMs: Long, retryMs: Long = 1_000): Long? = (nowMs + retryMs).takeIf { canRenew(it) }
}

/**
 * Engine session hand-over (connect contract draft 2, 4.3): ask the backend for a fresh grant 15 minutes before
 * `endsAt`, retrying every 60 s, and warn the user from 15 minutes out while it keeps failing.
 */
internal class SessionHandover(private val endsAtMs: Long, private val leadMs: Long = 15 * 60_000L,
    private val retryMs: Long = 60_000L) {
    private var nextAttemptMs = endsAtMs - leadMs
    var failures = 0
        private set

    fun due(nowMs: Long): Boolean = nowMs >= nextAttemptMs && nowMs < endsAtMs
    fun attemptFailed(nowMs: Long) { failures++; nextAttemptMs = nowMs + retryMs }
    fun msLeft(nowMs: Long): Long = (endsAtMs - nowMs).coerceAtLeast(0)
    /** The UI shows the early warning only after a real failed attempt, never for a renewal that simply has not run. */
    fun warn(nowMs: Long): Boolean = failures > 0 && nowMs < endsAtMs
    fun ended(nowMs: Long): Boolean = nowMs >= endsAtMs
}
