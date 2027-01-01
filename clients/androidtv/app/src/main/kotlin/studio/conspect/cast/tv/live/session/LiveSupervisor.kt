package studio.conspect.cast.tv.live.session

/**
 * Clears every hold while the user's intent is live (owner decision, #1070: only the user's stop or the phone dying
 * ends a broadcast). Pure and single-threaded like [LegMachine]: the owner (the live service) posts [SupEvent]s and
 * performs the [SupEffect]s. The legs redial ordinary failures themselves; this handles what a redial cannot:
 *
 * - [HoldKind.SESSION] (the engine does not know our token, or an unnamed 410): get a fresh grant and open a new
 *   session, with backoff for ever while the backend is unreachable, and keep retrying the engine meanwhile. A refused
 *   refresh token (invalid_grant) is only a notice ("Sign in again"): it never stops or pauses a leg that is sending,
 *   and a held leg keeps being retried against the engine while it is outstanding.
 * - No AAC config ([NO_AUDIO_CONFIG]; only a publish leg with no picture holds for it): the same encoding again with
 *   backoff. It says nothing about video, so the ladder is not touched.
 * - [HoldKind.ENCODING] on publish: step down the video ladder (Baseline at each rung, best first), then audio only
 *   while video is retried every [videoRetryMs]; if nothing works, retry the whole ladder every [heldRetryMs]. That
 *   ladder is only for an unnamed refusal (close 422 alone) or the phone's own encoder failing. A refusal ingest names
 *   ([IngestRefusal]) gets its own remedy instead: smaller for size, a lower standard rate not below the programme's
 *   for rate, and for format or catalog never smaller: the other packaging (AVC1 + avcC) once, then which part is
 *   refused (the picture alone, then the sound alone) while the other goes on, then the same quality with backoff.
 *   A refused part is always said ([Notice.Refused]); an audio refusal never stops video, nor the reverse.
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

/** H.264 packaging: AVC3 = Annex-B with inline SPS/PPS (the default); AVC1 = length-prefixed with an avcC record. */
internal enum class VideoFormat { AVC3, AVC1 }

/** What the publisher sends. [video] null = audio only; [audio] false = camera only. */
internal data class Encoding(val video: VideoStep?, val audio: Boolean, val format: VideoFormat = VideoFormat.AVC3) {
    init { require(video != null || audio) }
}

/** A part of the broadcast the studio refused, held off while the rest goes on. */
internal enum class RefusedPart { PICTURE, SOUND }

internal enum class RenewOutcome { OK, BACKEND_UNREACHABLE, REFRESH_REFUSED }

internal sealed class SupEvent {
    data class LegHeld(val leg: LegId, val failure: LegFailure, val kind: HoldKind, val nowMs: Long) : SupEvent()
    data class LegLive(val leg: LegId, val nowMs: Long) : SupEvent()
    /** The studio reports receipt of all expected tracks, not just an open transport. */
    data class PublishAccepted(val nowMs: Long) : SupEvent()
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
    /** The studio refused [part] ([reason]: its named refusal, null when unnamed or a local encoder fault): the rest
     *  goes on and the part is tried again by itself (lead: never sound only without saying so). */
    data class Refused(val part: RefusedPart, val reason: IngestRefusal?) : Notice()
}

internal class LiveSupervisor(
    /** Best first. Empty for mic-only. */
    private val videoLadder: List<VideoStep>,
    private val wantAudio: Boolean,
    private val renewBackoffMs: LongArray = longArrayOf(2_000, 5_000, 15_000, 30_000, 60_000),
    private val heldRetryMs: Long = 60_000,
    private val videoRetryMs: Long = 120_000,
    /** The programme's frame rate when known: a rate refusal may step to a lower standard rate, never below it. */
    private val programmeFps: Int? = null,
    /** Retrying the same encoding after a refusal nothing else fixes. */
    private val refusedBackoffMs: LongArray = longArrayOf(5_000, 15_000, 30_000, 60_000),
) {
    init { require(videoLadder.isNotEmpty() || wantAudio) }

    private var videoIndex = 0
    var encoding: Encoding = Encoding(videoLadder.firstOrNull(), wantAudio)
        private set
    private val held = HashMap<LegId, HoldKind>()
    private val person = HashMap<LegId, PersonReason>()
    private val retryAt = HashMap<LegId, Long>()
    private var renewing = false
    private var renewAttempts = 0
    private var nextRenewAllowedAt = 0L
    private var renewAt: Long? = null
    private var signInNeeded = false
    private var videoRetryAt: Long? = null
    private var nothingWorks = false
    /** The rate a rate refusal stepped to (null: the ladder's own). */
    private var fps: Int? = null
    private var formatTried = false
    /** Finding which part a format refusal is about: the picture alone, then the sound alone. */
    private var isolating: RefusedPart? = null
    private var refusedPart: RefusedPart? = null
    private var lastRefusal: IngestRefusal? = null
    private var soundRetryAt: Long? = null
    /** After a refusal nothing changes: this encoding again at the next retry. */
    private var retryAs: Encoding? = null
    private var refusedRetries = 0

    val notices: Set<Notice> get() = buildSet {
        if (renewing || renewAt != null) add(Notice.Renewing)
        if (signInNeeded) add(Notice.SignInNeeded)
        if (encoding.video == null && videoLadder.isNotEmpty()) {
            add(Notice.AudioOnly)
            add(Notice.Refused(RefusedPart.PICTURE, if (refusedPart == RefusedPart.PICTURE) lastRefusal else null))
        }
        if (refusedPart == RefusedPart.SOUND && !encoding.audio && wantAudio) add(Notice.Refused(RefusedPart.SOUND, lastRefusal))
        encoding.video?.let { if (videoIndex > 0) add(Notice.Reduced(it)) }
        person.forEach { (leg, r) -> add(Notice.Person(leg, r)) }
    }

    fun on(e: SupEvent): List<SupEffect> = when (e) {
        is SupEvent.LegHeld -> held(e)
        is SupEvent.LegLive -> {
            held.remove(e.leg); person.remove(e.leg); retryAt.remove(e.leg)
            if (e.leg == LegId.PUBLISH && sessionHeld().isEmpty()) {
                renewAttempts = 0
                nextRenewAllowedAt = 0L
                renewAt = null
            }
            emptyList()
        }
        is SupEvent.PublishAccepted -> { nothingWorks = false; publishLive(e.nowMs) }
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
                retryAt.remove(e.leg)
                emptyList()
            }
            HoldKind.SESSION -> when {
                signInNeeded -> later(e.leg, e.nowMs + heldRetryMs)
                renewing || renewAt != null -> emptyList() // one renewal serves every leg
                e.nowMs < nextRenewAllowedAt -> scheduleRenew(nextRenewAllowedAt)
                else -> renew()
            }
            HoldKind.ENCODING -> when {
                e.leg == LegId.RETURN -> later(e.leg, e.nowMs + heldRetryMs)
                // Not in the sound-only fallback: there the ladder below goes back to the picture.
                (e.failure as? LegFailure.Codec)?.detail == NO_AUDIO_CONFIG &&
                    (encoding.video != null || videoLadder.isEmpty()) ->
                    later(e.leg, e.nowMs + refusedBackoffMs[minOf(refusedRetries++, refusedBackoffMs.lastIndex)])
                // Unnamed (close 422 alone, or the phone's own encoder failing): the ladder, as before.
                (e.failure as? LegFailure.Codec)?.refusal == null -> stepDown(e.nowMs)
                else -> refused(checkNotNull((e.failure as LegFailure.Codec).refusal), e.nowMs)
            }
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

    /**
     * A named refusal (lead, #1070). Size: the next smaller rung at the full rate. Rate: a lower standard rate only if
     * one is at or above the programme's, else the picture is refused. Format, catalog or unknown: never smaller; the
     * other packaging once, then which part is refused (picture alone, then sound alone), the rest going on; if
     * nothing is accepted, the same encoding again with backoff.
     */
    private fun refused(r: IngestRefusal, nowMs: Long): List<SupEffect> {
        lastRefusal = r
        val v = encoding.video
        return when (r.action) {
            IngestRefusal.Action.SMALLER ->
                if (v != null && videoIndex < videoLadder.lastIndex) { videoIndex++; reconfigure(encoding.copy(video = rung())) }
                else pictureRefused(nowMs)
            IngestRefusal.Action.RATE -> {
                val now = v?.fps ?: return retrySame(nowMs)
                val lower = programmeFps?.let { p -> STANDARD_FPS.filter { it in p until now }.maxOrNull() }
                if (lower != null) { fps = lower; reconfigure(encoding.copy(video = rung())) } else pictureRefused(nowMs)
            }
            IngestRefusal.Action.FORMAT -> when {
                // A retry of a part already known refused: back to the part that works.
                refusedPart == RefusedPart.PICTURE && v != null && isolating == null -> pictureRefused(nowMs)
                refusedPart == RefusedPart.SOUND && encoding.audio && v != null && isolating == null -> soundRefused(nowMs)
                v != null && !formatTried && isolating == null -> {
                    formatTried = true
                    reconfigure(encoding.copy(format = if (encoding.format == VideoFormat.AVC3) VideoFormat.AVC1 else VideoFormat.AVC3))
                }
                v != null && encoding.audio && isolating == null -> { isolating = RefusedPart.PICTURE; reconfigure(encoding.copy(audio = false)) }
                isolating == RefusedPart.PICTURE && wantAudio -> { isolating = RefusedPart.SOUND; reconfigure(Encoding(null, true, encoding.format)) }
                else -> { isolating = null; retrySame(nowMs) }
            }
        }
    }

    /** The current rung, at the rate a rate refusal chose. */
    private fun rung(): VideoStep = videoLadder[videoIndex].let { s -> fps?.let { s.copy(fps = it) } ?: s }

    /** The picture is refused at every size this app may send: sound only, said, and the picture tried again. */
    private fun pictureRefused(nowMs: Long): List<SupEffect> {
        if (!wantAudio) return retrySame(nowMs)
        refusedPart = RefusedPart.PICTURE
        videoRetryAt = nowMs + videoRetryMs
        return reconfigure(Encoding(null, true, encoding.format)) + SupEffect.ScheduleTick(nowMs + videoRetryMs)
    }

    /** The sound is refused while the picture is accepted: picture only, said, and the sound tried again. */
    private fun soundRefused(nowMs: Long): List<SupEffect> {
        soundRetryAt = nowMs + videoRetryMs
        return reconfigure(encoding.copy(audio = false)) + SupEffect.ScheduleTick(nowMs + videoRetryMs)
    }

    private fun retrySame(nowMs: Long): List<SupEffect> {
        val full = Encoding(if (videoLadder.isEmpty()) null else rung(), wantAudio, encoding.format)
        retryAs = full
        val wait = refusedBackoffMs[minOf(refusedRetries++, refusedBackoffMs.lastIndex)]
        return later(LegId.PUBLISH, nowMs + wait)
    }

    private fun reconfigure(next: Encoding): List<SupEffect> {
        encoding = next
        held.remove(LegId.PUBLISH)
        return listOf(SupEffect.Reconfigure(next))
    }

    /** The publish leg is live with [encoding]: what an isolation found, and the refused part's retry. */
    private fun publishLive(nowMs: Long): List<SupEffect> {
        val both = (encoding.video != null || videoLadder.isEmpty()) && (encoding.audio || !wantAudio)
        val fx = when {
            isolating == RefusedPart.PICTURE -> {
                // The picture alone is accepted: the sound was refused.
                isolating = null; refusedPart = RefusedPart.SOUND
                soundRetryAt = nowMs + videoRetryMs
                listOf(SupEffect.ScheduleTick(nowMs + videoRetryMs))
            }
            isolating == RefusedPart.SOUND -> {
                isolating = null; refusedPart = RefusedPart.PICTURE
                videoRetryAt = nowMs + videoRetryMs
                listOf(SupEffect.ScheduleTick(nowMs + videoRetryMs))
            }
            both -> { refusedPart = null; refusedRetries = 0; retryAs = null; emptyList() }
            else -> emptyList()
        }
        // A retry timer may have fired while publish was held. Re-arm it from the live transition,
        // not from an already-consumed deadline; leave RETURN's independent retry untouched.
        val retryDeadlines = listOfNotNull(videoRetryAt, soundRetryAt).filter { it <= nowMs }
        if (retryDeadlines.isNotEmpty()) {
            val at = maxOf(nowMs, retryDeadlines.minOrNull()!!)
            if (videoRetryAt != null && videoRetryAt!! <= nowMs) videoRetryAt = at
            if (soundRetryAt != null && soundRetryAt!! <= nowMs) soundRetryAt = at
            return fx + SupEffect.ScheduleTick(at)
        }
        return fx
    }

    private fun renew(): List<SupEffect> {
        renewing = true
        renewAt = null
        // Signing in supersedes any old-session retry still queued for these legs.
        sessionHeld().forEach { retryAt.remove(it) }
        return listOf(SupEffect.RenewSession)
    }

    private fun scheduleRenew(at: Long): List<SupEffect> {
        renewAt = at
        return listOf(SupEffect.ScheduleTick(at))
    }

    private fun renewed(e: SupEvent.Renewed): List<SupEffect> {
        renewing = false
        if (sessionHeld().isEmpty()) return emptyList()
        // A new credential is not proof of recovery: its next lease can fail again.
        val wait = renewBackoffMs[minOf(renewAttempts, renewBackoffMs.lastIndex)]
        renewAttempts = minOf(renewAttempts + 1, renewBackoffMs.lastIndex)
        nextRenewAllowedAt = e.nowMs + wait
        return when (e.outcome) {
            RenewOutcome.OK -> {
                signInNeeded = false
                if (e.person != null) {
                    // The backend named a human decision (member removed, engine unlinked).
                    sessionHeld().forEach {
                        person[it] = e.person
                        held[it] = HoldKind.PERSON
                        retryAt.remove(it)
                    }
                    emptyList()
                } else sessionHeld().map { held.remove(it); SupEffect.Resume(it) }
            }
            RenewOutcome.BACKEND_UNREACHABLE -> {
                // Try the engine first. Only a fresh session refusal should start the next renewal.
                sessionHeld().flatMap { later(it, nextRenewAllowedAt) }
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
            renewAt = null
            if (sessionHeld().isNotEmpty()) {
                fx += renew()
            }
        } }
        for ((leg, at) in retryAt.entries.toList()) {
            if (nowMs < at || leg !in held) continue
            retryAt.remove(leg)
            val again = retryAs
            if (leg == LegId.PUBLISH && again != null) {
                retryAs = null
                encoding = again
                fx += SupEffect.Reconfigure(again)
                held.remove(leg)
            } else if (leg == LegId.PUBLISH && nothingWorks) {
                nothingWorks = false
                videoIndex = 0
                encoding = Encoding(videoLadder.firstOrNull(), wantAudio)
                fx += SupEffect.Reconfigure(encoding)
                held.remove(leg)
            } else {
                // A leg testing its old credential is no longer waiting for a renewal.
                if (held[leg] == HoldKind.SESSION) held.remove(leg)
                fx += SupEffect.Resume(leg)
            }
        }
        videoRetryAt?.let { at ->
            if (nowMs >= at && encoding.video == null && videoLadder.isNotEmpty() && LegId.PUBLISH !in held) {
                // Audio only is live: try video again, at the lowest rung after an unnamed refusal (the ladder), at the
                // refused rung after a named one; a refusal falls back to audio only.
                videoRetryAt = null
                if (refusedPart != RefusedPart.PICTURE) videoIndex = videoLadder.lastIndex
                encoding = Encoding(rung(), wantAudio, encoding.format)
                fx += SupEffect.Reconfigure(encoding)
            }
        }
        soundRetryAt?.let { at ->
            if (nowMs >= at && !encoding.audio && wantAudio && LegId.PUBLISH !in held) {
                soundRetryAt = null
                encoding = encoding.copy(audio = true)
                fx += SupEffect.Reconfigure(encoding)
            }
        }
        return fx.distinct()
    }

    companion object {
        /** [LegFailure.Codec.detail] when the AAC encoder gave no config and there is no picture to send instead. */
        const val NO_AUDIO_CONFIG = "audio encoder produced no config"

        /** Rates a rate refusal may step to, never below the programme's (#1156). */
        val STANDARD_FPS = listOf(60, 50, 30, 25, 24)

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
