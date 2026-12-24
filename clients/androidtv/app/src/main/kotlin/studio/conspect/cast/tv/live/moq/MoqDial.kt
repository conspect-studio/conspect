package studio.conspect.cast.tv.live.moq

import dev.moq.Moq
import kotlinx.coroutines.withTimeout
import studio.conspect.cast.tv.live.session.LegFailure
import studio.conspect.cast.tv.live.session.Redact
import studio.conspect.cast.tv.live.session.closeCodeFailure
import uniffi.moq.MoqException

/**
 * TLS for MoQ dials. Production trusts the platform roots only. [fingerprints] (hex SHA-256 of the DER certificate)
 * pin a self-signed engine certificate, which the CI probe and LAN engines use; verification is never switched off.
 */
internal data class MoqTls(val fingerprints: List<String> = emptyList()) {
    init { require(fingerprints.all { it.length == 64 && it.all { c -> c in '0'..'9' || c in 'a'..'f' } }) }
}

/**
 * One-shot dial (moq-interop.md publish rule 9 and the lead's rule): `reconnect = false`, WebSocket fallback off,
 * a fresh single-use ticket per dial. The URL is the lease URL exactly as given.
 */
internal suspend fun dialMoq(url: String, tls: MoqTls, timeoutMs: Long = 10_000): Moq = withTimeout(timeoutMs) {
    Moq.connect(
        url = url,
        tlsFingerprints = tls.fingerprints.takeIf { it.isNotEmpty() },
        reconnect = false,
        websocketEnabled = false,
    )
}

/** Classify a MoQ library failure. Never includes the URL or ticket in the detail. */
internal fun classifyMoq(e: Throwable): LegFailure {
    closeCodeFailure(e.message)?.let { return it }
    return when (e) {
        // The ticket, not the session: a new lease is requested for the redial (see LegFailure.TicketRejected).
        is MoqException.Unauthorized -> LegFailure.TicketRejected(401)
        is MoqException.Forbidden -> LegFailure.TicketRejected(403)
        is MoqException.Codec, is MoqException.Unsupported -> LegFailure.Codec(Redact.text(e.message))
        is MoqException.Busy -> LegFailure.Capacity(503)
        is kotlinx.coroutines.TimeoutCancellationException -> LegFailure.Network("timeout")
        else -> LegFailure.Network(e.javaClass.simpleName + ": " + Redact.text(e.message))
    }
}
