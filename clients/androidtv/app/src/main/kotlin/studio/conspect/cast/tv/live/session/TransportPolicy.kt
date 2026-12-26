package studio.conspect.cast.tv.live.session

/**
 * Transport ladder and failure handling for one media leg (#1070, ADR-0107): MoQ first, then WebRTC, never frames.
 * Pure decisions; the legs report what happened and do what they are told.
 */
internal enum class Transport(val label: String) { MOQ("MoQ"), WEBRTC("WebRTC") }

/**
 * Why a leg failed. Classified from HTTP status / problem type and from the MoQ exception kind.
 *
 * Owner decision (#1070): nothing ends a broadcast except the user's explicit stop or a flat battery. So every class
 * below is either retried for ever ([Next.Retry]) or held for the supervisor ([HoldKind]), which always works to
 * clear it. Only [PersonNeeded] waits for a human, and only for a distinct reason the engine or backend named.
 */
internal sealed class LegFailure {
    /** QUIC could not connect, timed out, or the transport dropped. */
    data class Network(val detail: String) : LegFailure()
    /** No media for too long while connected. Treated like a drop. */
    data object Stalled : LegFailure()
    /** The MoQ relay refused the ticket (Unauthorized/Forbidden at dial or mid-session, close 401/403/408, end_reason
     *  revoked/expired): the ticket or lease, not the session. A fresh lease and a redial. */
    data class TicketRejected(val status: Int) : LegFailure()
    /** 404 not a MoQ source / 503 moq-unavailable / no attachment: MoQ is not offered here. Fallback allowed. */
    data class Unavailable(val status: Int) : LegFailure()
    /** 409 another publisher (often our own half-open session), 503 capacity, 429, 5xx: transient. [retryAfterMs] is the
     *  server's Retry-After, honoured as the minimum wait. */
    data class Busy(val status: Int, val retryAfterMs: Long? = null) : LegFailure()
    /** A 403/422 without the engine's problem type (a proxy, a deploy in progress): not trusted as final. Retried
     *  slowly; shown to the user only once confirmed repeatedly ([TransportPolicy.refusalConfirmed]). */
    data class Refused(val status: Int) : LegFailure()
    /** The engine does not know our session token (401 on its own endpoint): a new grant (draft 3). */
    data class SessionAuth(val status: Int) : LegFailure()
    /** 410 session-ended. */
    data object SessionEnded : LegFailure()
    /** The engine refused our codec or catalog, or the device cannot decode what it sends. [refusal]: moq-ingest's
     *  named refusal when the status gave one; null for a local codec fault or an unnamed refusal. */
    data class Codec(val detail: String, val refusal: IngestRefusal? = null) : LegFailure()
    /** A human decision the engine/backend named with a stable reason. The only class that waits for a person. */
    data class PersonNeeded(val reason: PersonReason) : LegFailure()

    /** Held for the supervisor (new session, other encoding, a person); everything else is redialled by the leg. */
    val hold: HoldKind? get() = when (this) {
        is SessionAuth, SessionEnded -> HoldKind.SESSION
        is Codec -> HoldKind.ENCODING
        is PersonNeeded -> HoldKind.PERSON
        else -> null
    }

    companion object {
        /** Stable problem-type suffixes for human decisions (account-engines-2 draft 3, moq-ingest). Anything else is
         *  transient. */
        private val PERSON = PersonReason.entries.associateBy { it.code }

        fun personFrom(problemType: String?): PersonReason? =
            problemType?.substringAfterLast('/')?.let { PERSON[it] }

        /** HTTP status of an engine exchange call (lease POST, WHIP/WHEP, session). */
        fun fromHttp(status: Int, problemType: String? = null, retryAfterMs: Long? = null): LegFailure {
            personFrom(problemType)?.let { return PersonNeeded(it) }
            val engine = problemType != null // problem+json with a type: the engine answered, not a proxy
            return when {
                status == 401 -> SessionAuth(401)
                // Draft 3: an unnamed 403 is transient (proxy, deploy, a role check in flight); named ones returned above.
                status == 403 -> Refused(403)
                status == 410 -> SessionEnded
                status == 409 || status == 429 -> Busy(status, retryAfterMs)
                status == 503 && problemType?.contains("capacity") == true -> Busy(status, retryAfterMs)
                status == 404 || status == 501 || (status == 503 && problemType?.contains("moq-unavailable") == true) ->
                    Unavailable(status)
                status == 415 || status == 422 -> if (engine) Codec("http $status") else Refused(status)
                status >= 500 -> Busy(status, retryAfterMs)
                else -> Network(if (status == 0) "no response" else "http $status")
            }
        }
    }
}

internal enum class HoldKind { SESSION, ENCODING, PERSON }

/** Human decisions, each a distinct `…/problems/<code>` from the engine or backend (draft 3: usually a 410; role-changed
 *  is a 403 on connect). An unknown reason is transient. */
internal enum class PersonReason(val code: String) {
    TAKEN_OVER("taken-over"), OPERATOR_ENDED("operator-ended"), MEMBER_REMOVED("member-removed"),
    /** Only as a refusal (403/410): the user lost the right to send. A promotion is never a refusal, so never this. */
    ROLE_CHANGED("role-changed"), ENGINE_UNLINKED("engine-unlinked"), USER_STOPPED("user-stopped"),
    ORGANISATION_ENDED("organisation-ended"), ACCOUNT_ENDED("account-ended"),
    /** The credential was revoked (by the user elsewhere, an admin, or the backend): never renewed by itself. */
    REVOKED("revoked"),
}

internal sealed class Next {
    data class Retry(val transport: Transport, val delayMs: Long, val attempt: Int) : Next()
    /** For the supervisor: a new session, another encoding, or a person. Never an end. */
    data class Hold(val failure: LegFailure, val kind: HoldKind) : Next()
}

/**
 * One policy per leg (publish or play) per engine session. [allowed] is the ordered attachment list from the
 * connect response: a transport the engine did not offer is never tried.
 *
 * - No attempt limit: retries go on for ever, the delay capped at the last [backoffMs] step; [LegFailure.Refused]
 *   uses the slower [refusedBackoffMs]; a server Retry-After is the minimum wait.
 * - MoQ to WebRTC: once MoQ carried media, a drop redials MoQ, but that memory is cleared on a network change and
 *   after [forgetWorkedMs] without media, so a network that blocks UDP still reaches WebRTC. On WebRTC, every network
 *   change and every WebRTC drop tries MoQ first again (MoQ is preferred whenever it works).
 */
internal class TransportPolicy(
    private val allowed: List<Transport>,
    private val moqAttemptsBeforeFallback: Int = 2,
    private val backoffMs: LongArray = longArrayOf(500, 1_000, 2_000, 4_000, 8_000),
    private val refusedBackoffMs: LongArray = longArrayOf(5_000, 15_000, 30_000, 60_000),
    private val forgetWorkedMs: Long = 30_000,
    /** Consecutive refusals spanning at least [refusalConfirmMs] before the user is told. */
    private val refusalConfirmations: Int = 4,
    private val refusalConfirmMs: Long = 60_000,
) {
    init { require(allowed.isNotEmpty() && allowed.distinct() == allowed) }

    var current: Transport = allowed.first()
        private set
    /** True once the current transport carried media; cleared by a network change or a long outage. */
    private var worked = false
    private var lastMediaMs: Long? = null
    private var attempts = 0
    private var refusals = 0
    private var firstRefusalMs = 0L

    /** True once a proxy-like refusal persisted long enough to tell the user (retries continue regardless). */
    val refusalConfirmed: Boolean get() = refusals >= refusalConfirmations

    /** The leg started carrying media (first frame decoded, or publisher accepted and first frame written). */
    fun succeeded(nowMs: Long = 0) { worked = true; lastMediaMs = nowMs; attempts = 0; refusals = 0 }

    /** After a hold is resolved (new session, new encoding, person decided): start the backoff again. */
    fun resumed() { attempts = 0; refusals = 0 }

    /** A new default network: forget that MoQ worked (UDP may be blocked here) and prefer MoQ again. */
    fun networkChanged() {
        worked = false
        attempts = 0
        if (current != allowed.first()) current = allowed.first()
    }

    fun failed(f: LegFailure, nowMs: Long = 0): Next {
        f.hold?.let { return Next.Hold(f, it) }
        val since = lastMediaMs
        if (worked && since != null && nowMs - since >= forgetWorkedMs) worked = false
        if (f is LegFailure.Refused) {
            if (refusals == 0) firstRefusalMs = nowMs
            refusals++
            if (refusals >= refusalConfirmations && nowMs - firstRefusalMs < refusalConfirmMs) refusals = refusalConfirmations - 1
        } else refusals = 0
        attempts++
        if (current == Transport.WEBRTC && allowed.first() == Transport.MOQ) {
            // A WebRTC drop: MoQ first again, then back to WebRTC through the usual fallback rule.
            current = Transport.MOQ
            attempts = 1
            worked = false
            return Next.Retry(current, 0, attempts)
        }
        val canFallBack = current == Transport.MOQ && Transport.WEBRTC in allowed && !worked
        val fallback = canFallBack && (f is LegFailure.Unavailable || attempts >= moqAttemptsBeforeFallback)
        if (fallback) {
            current = Transport.WEBRTC
            attempts = 0
            return Next.Retry(current, 0, 1)
        }
        val ladder = if (f is LegFailure.Refused) refusedBackoffMs else backoffMs
        var delay = ladder[minOf(attempts - 1, ladder.lastIndex)]
        if (f is LegFailure.Busy && f.retryAfterMs != null) delay = maxOf(delay, minOf(f.retryAfterMs, MAX_RETRY_AFTER_MS))
        return Next.Retry(current, delay, attempts)
    }

    companion object {
        /** A Retry-After beyond this is clamped: a broken header must not park a live broadcast for hours. */
        const val MAX_RETRY_AFTER_MS = 5 * 60_000L

        /** RFC 9110 Retry-After: delta-seconds only (an HTTP-date is ignored rather than trusting the clock). */
        fun retryAfterMs(header: String?): Long? =
            header?.trim()?.toLongOrNull()?.takeIf { it >= 0 }?.let { minOf(it, 86_400L) * 1_000 }
    }
}

/**
 * Playback lease timing (connect contract, "Playback renewal": a MoQ playback lease lives at most 60 s by design).
 * - The deadline counts from when the request STARTED, on this phone's monotonic clock: a slow response or skew
 *   between engine and phone never extends authorisation, and needs no extra allowance.
 * - Renewal starts at half the lifetime ([renewFraction]), so a lease, a dial on mobile data and a keyframe have
 *   about 25 s and several retries, with backoff 1, 2, 4 s ([backoffMs]).
 * - The old leg is stopped [marginMs] before the deadline (capped at 5 % of the lifetime) when nothing replaced it.
 *   Why a margin at all: the engine ends the subscription itself at the deadline; stopping one second earlier makes
 *   the drop ours (counted, logged, redialled at once) rather than a track ending at an unknown moment mid-group.
 */
internal data class LeaseTimer(val requestStartedMs: Long, val expiresInMs: Long,
    val renewFraction: Double = 0.5, val marginMs: Long = 1_000, val minWindowMs: Long = 1_500) {
    init { require(expiresInMs in 1..2_147_483_647L) { "invalid lease expiry" } }
    val deadlineMs: Long get() = requestStartedMs + expiresInMs
    val renewAtMs: Long get() = requestStartedMs + (expiresInMs * renewFraction).toLong()
    val stopAtMs: Long get() = deadlineMs - minOf(marginMs, expiresInMs / 20)
    /** A renewal attempt may start only with at least [minWindowMs] left. */
    fun canRenew(nowMs: Long): Boolean = stopAtMs - nowMs >= minWindowMs
    fun retryRenewAt(nowMs: Long, retryMs: Long = 1_000): Long? = (nowMs + retryMs).takeIf { canRenew(it) }
    /** Short backoff between failed attempts: 1, 2, 4, 4 ... s. */
    fun backoffMs(attempt: Int): Long = 1_000L shl (attempt - 1).coerceIn(0, 2)
}

/**
 * Connect contract draft 3 (account-engines-2): `sessionEndsAt` no longer ends a running session; it only limits
 * starting something new. The same ces1 token stays valid for redial while the session lives (including a grace of at
 * least an hour after transport loss, and across engine restarts). A new grant opens a new engine session, which for
 * the same object is a takeover, so a new grant is fetched ONLY when [needsNewGrant] says so.
 */
internal object GrantRule {
    enum class Why { NEW_OBJECT_OR_OPERATION, UNKNOWN_TOKEN, SESSION_ENDED }

    /** [unknownToken]: the engine answered 401 to our ces1. [sessionEnded]: an unnamed 410. */
    fun needsNewGrant(startingSomethingNew: Boolean, unknownToken: Boolean, sessionEnded: Boolean): Why? = when {
        startingSomethingNew -> Why.NEW_OBJECT_OR_OPERATION
        unknownToken -> Why.UNKNOWN_TOKEN
        sessionEnded -> Why.SESSION_ENDED
        else -> null
    }
}
