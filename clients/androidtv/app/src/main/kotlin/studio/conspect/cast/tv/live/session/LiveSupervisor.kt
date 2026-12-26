package studio.conspect.cast.tv.live.session

/**
 * Clears every hold while the user's intent is live (owner decision, #1070: only the user's stop or a flat battery
 * ends a broadcast). Pure and single-threaded like [LegMachine]: the owner (the live service) posts [SupEvent]s and
 * performs the [SupEffect]s. The legs redial ordinary failures themselves; this handles what a redial cannot:
 *
 * - [HoldKind.SESSION] (the engine does not know our token, or an unnamed 410): get a fresh grant and open a new
 *   session, with backoff for ever while the backend is unreachable, and keep retrying the engine meanwhile. A refused
 *   refresh token (invalid_grant) is only a notice ("Sign in again"): it never stops or pauses a leg that is sending,
 *   and a held leg keeps being retried against the engine while it is outstanding.
 * - [HoldKind.ENCODING] on publish: step down the video ladder (Baseline at each rung, best first), then audio only
 *   while video is retried every [videoRetryMs]; if nothing works, retry the whole ladder every [heldRetryMs].
 *   On the return leg: retry every [heldRetryMs] (the decoder or stream may recover).
 * - [HoldKind.PERSON]: the only hold that waits, for a reason the engine or backend named; [SupEvent.PersonDecided]
 *   resumes it.
 *
 * Isolation: an event from the return leg never produces an effect on the publish leg. A session renewal does not
 * tear down a leg that is still sending; new leases simply use the new session.
 */
internal enum class LegId { PUBLISH, RETURN }

internal data class VideoStep(val width: Int, val height: Int, val fps: Int) {
    init { require(width > 0 && height > 0 && fps > 0) }
    override fun toString() = "${width}x$height@$fps"
}

/** What the publisher sends. [video] null = audio only; [audio] false = camera only. */
internal data class Encoding(val video: VideoStep?, val audio: Boolean) {
    init { require(video != null || audio) }
}

internal enum class RenewOutcome { OK, BACKEND_UNREACHABLE, REFRESH_REFUSED }

internal sealed class SupEvent {
    data class LegHeld(val leg: LegId, val failure: LegFailure, val kind: HoldKind, val nowMs: Long) : SupEvent()
    data class LegLive(val leg: LegId, val nowMs: Long) : SupEvent()
    data class Renewed(val outcome: RenewOutcome, val nowMs: Long, val person: PersonReason? = null) : SupEvent()
    data class SignedIn(val nowMs: Long) : SupEvent()
    /** The OAuth refresh token was refused (invalid_grant) by the account's own refresh, independent of the engine:
     *  a notice only. Draft 3: the engine session outlives sign-in, so nothing sending is touched. */
    data class RefreshRefused(val nowMs: Long) : SupEvent()
    data class PersonDecided(val leg: LegId, val nowMs: Long) : SupEvent()
    data class Tick(val nowMs: Long) : SupEvent()
}

internal sealed class SupEffect {
    data object RenewSession : SupEffect()
    /** Replace the publisher (and its encoders) with one for [encoding] and start it. Done while the old one may
     *  still be sending audio only: make before break is the owner's job. */
    data class Reconfigure(val encoding: Encoding) : SupEffect()
    data class Resume(val leg: LegId) : SupEffect()
    /** Post [SupEvent.Tick] at [atMs] (the owner may coalesce). */
    data class ScheduleTick(val atMs: Long) : SupEffect()
}

internal sealed class Notice {
    data object Renewing : Notice()
    data object SignInNeeded : Notice()
    data object AudioOnly : Notice()
    data class Reduced(val step: VideoStep) : Notice()
    data class Person(val leg: LegId, val reason: PersonReason) : Notice()
}

internal class LiveSupervisor(
    /** Best first. Empty for mic-only. */
    private val videoLadder: List<VideoStep>,
    private val wantAudio: Boolean,
    private val renewBackoffMs: LongArray = longArrayOf(2_000, 5_000, 15_000, 30_000, 60_000),
    private val heldRetryMs: Long = 60_000,
    private val videoRetryMs: Long = 120_000,
) {
    init { require(videoLadder.isNotEmpty() || wantAudio) }

    private var videoIndex = 0
    var encoding: Encoding = Encoding(videoLadder.firstOrNull(), wantAudio)
        private set
    private val held = HashMap<LegId, HoldKind>()
    private val person = HashMap<LegId, PersonReason>()
    private val retryAt = HashMap<LegId, Long>()
    private var renewing = false
    private var renewFailures = 0
    private var renewAt: Long? = null
    private var signInNeeded = false
    private var videoRetryAt: Long? = null
    private var nothingWorks = false

    val notices: Set<Notice> get() = buildSet {
        if (renewing || renewAt != null) add(Notice.Renewing)
        if (signInNeeded) add(Notice.SignInNeeded)
        if (encoding.video == null && videoLadder.isNotEmpty()) add(Notice.AudioOnly)
        encoding.video?.let { if (videoIndex > 0) add(Notice.Reduced(it)) }
        person.forEach { (leg, r) -> add(Notice.Person(leg, r)) }
    }

    fun on(e: SupEvent): List<SupEffect> = when (e) {
        is SupEvent.LegHeld -> held(e)
        is SupEvent.LegLive -> {
            held.remove(e.leg); person.remove(e.leg); retryAt.remove(e.leg)
            if (e.leg == LegId.PUBLISH) nothingWorks = false
            emptyList()
        }
        is SupEvent.Renewed -> renewed(e)
        is SupEvent.SignedIn -> { signInNeeded = false; if (sessionHeld().isNotEmpty() && !renewing) renew() else emptyList() }
        is SupEvent.RefreshRefused -> { signInNeeded = true; emptyList() }
        is SupEvent.PersonDecided -> if (person.remove(e.leg) != null) {
            held.remove(e.leg); listOf(SupEffect.Resume(e.leg))
        } else emptyList()
        is SupEvent.Tick -> tick(e.nowMs)
    }

    private fun held(e: SupEvent.LegHeld): List<SupEffect> {
        held[e.leg] = e.kind
        return when (e.kind) {
            HoldKind.PERSON -> {
                val reason = (e.failure as? LegFailure.PersonNeeded)?.reason ?: PersonReason.TAKEN_OVER
                person[e.leg] = reason
                emptyList()
            }
            HoldKind.SESSION -> when {
                signInNeeded -> later(e.leg, e.nowMs + heldRetryMs)
                renewing || renewAt != null -> emptyList() // one renewal serves every leg
                else -> renew()
            }
            HoldKind.ENCODING -> if (e.leg == LegId.RETURN) later(e.leg, e.nowMs + heldRetryMs) else stepDown(e.nowMs)
        }
    }

    private fun stepDown(nowMs: Long): List<SupEffect> {
        val v = encoding.video
        val next = when {
            v != null && videoIndex < videoLadder.lastIndex -> { videoIndex++; Encoding(videoLadder[videoIndex], wantAudio) }
            v != null && wantAudio -> { videoRetryAt = nowMs + videoRetryMs; Encoding(null, true) }
            else -> null
        }
        if (next == null) {
            // Nothing works (audio only refused too, or camera-only at the bottom rung): retry the whole ladder slowly.
            nothingWorks = true
            return later(LegId.PUBLISH, nowMs + heldRetryMs)
        }
        encoding = next
        held.remove(LegId.PUBLISH)
        val fx = mutableListOf<SupEffect>(SupEffect.Reconfigure(next))
        videoRetryAt?.let { if (next.video == null) fx += SupEffect.ScheduleTick(it) }
        return fx
    }

    private fun renew(): List<SupEffect> { renewing = true; renewAt = null; return listOf(SupEffect.RenewSession) }

    private fun renewed(e: SupEvent.Renewed): List<SupEffect> {
        renewing = false
        return when (e.outcome) {
            RenewOutcome.OK -> {
                renewFailures = 0; signInNeeded = false
                if (e.person != null) {
                    // The backend named a human decision (member removed, engine unlinked).
                    sessionHeld().forEach { person[it] = e.person; held[it] = HoldKind.PERSON }
                    emptyList()
                } else sessionHeld().map { held.remove(it); SupEffect.Resume(it) }
            }
            RenewOutcome.BACKEND_UNREACHABLE -> {
                val at = e.nowMs + renewBackoffMs[minOf(renewFailures, renewBackoffMs.lastIndex)]
                renewFailures++
                renewAt = at
                // Keep retrying the engine too: the old session may still be good (a proxy 401, a blip).
                listOf(SupEffect.ScheduleTick(at))
            }
            RenewOutcome.REFRESH_REFUSED -> {
                signInNeeded = true
                sessionHeld().flatMap { later(it, e.nowMs + heldRetryMs) }
            }
        }
    }

    private fun sessionHeld() = held.filterValues { it == HoldKind.SESSION }.keys.sorted()

    private fun later(leg: LegId, atMs: Long): List<SupEffect> {
        retryAt[leg] = atMs
        return listOf(SupEffect.ScheduleTick(atMs))
    }

    private fun tick(nowMs: Long): List<SupEffect> {
        val fx = mutableListOf<SupEffect>()
        renewAt?.let { if (nowMs >= it) {
            fx += renew()
            sessionHeld().forEach { leg -> fx += SupEffect.Resume(leg) }
        } }
        for ((leg, at) in retryAt.entries.toList()) {
            if (nowMs < at || leg !in held) continue
            retryAt.remove(leg)
            if (leg == LegId.PUBLISH && nothingWorks) {
                nothingWorks = false
                videoIndex = 0
                encoding = Encoding(videoLadder.firstOrNull(), wantAudio)
                fx += SupEffect.Reconfigure(encoding)
                held.remove(leg)
            } else fx += SupEffect.Resume(leg)
        }
        videoRetryAt?.let { at ->
            if (nowMs >= at && encoding.video == null && videoLadder.isNotEmpty() && LegId.PUBLISH !in held) {
                // Audio only is live: try video again at the lowest rung; a refusal falls back to audio only.
                videoRetryAt = null
                videoIndex = videoLadder.lastIndex
                encoding = Encoding(videoLadder.last(), wantAudio)
                fx += SupEffect.Reconfigure(encoding)
            }
        }
        return fx.distinct()
    }

    companion object {
        /** Baseline H.264 rungs no larger than [top], best first: top, 720p, 480p, 180p, all at the top's rate (orientation kept). */
        fun ladder(top: VideoStep): List<VideoStep> {
            val portrait = top.height > top.width
            fun step(short: Int, fps: Int): VideoStep {
                val long = (short * 16 / 9 + 1) / 2 * 2
                return if (portrait) VideoStep(short, long, fps) else VideoStep(long, short, fps)
            }
            val short = minOf(top.width, top.height)
            // Owner rule (#1156): smaller, never slower. Every rung at the top's rate, down to 320x180.
            return (listOf(top) + listOf(step(720, top.fps), step(480, top.fps), step(180, top.fps)).filter {
                minOf(it.width, it.height) < short
            }).distinct()
        }
    }
}
