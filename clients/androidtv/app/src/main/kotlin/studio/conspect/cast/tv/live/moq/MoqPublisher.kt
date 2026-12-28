package studio.conspect.cast.tv.live.moq

import android.os.SystemClock
import dev.moq.Moq
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import studio.conspect.cast.tv.live.adapt.LinkSample
import studio.conspect.cast.tv.live.adapt.LiveQualityController
import studio.conspect.cast.tv.live.adapt.QualityDecision
import studio.conspect.cast.tv.live.media.Avc1Config
import studio.conspect.cast.tv.live.media.Avc1Gate
import studio.conspect.cast.tv.live.media.EncodedUnit
import studio.conspect.cast.tv.live.session.EnginePublishLeases
import studio.conspect.cast.tv.live.session.IngestStatus
import studio.conspect.cast.tv.live.session.Lease
import studio.conspect.cast.tv.live.session.LeaseRefused
import studio.conspect.cast.tv.live.session.LeaseSource
import studio.conspect.cast.tv.live.session.LegEffect
import studio.conspect.cast.tv.live.session.LegEvent
import studio.conspect.cast.tv.live.session.LegFailure
import studio.conspect.cast.tv.live.session.LegMachine
import studio.conspect.cast.tv.live.session.LegState
import studio.conspect.cast.tv.live.session.Transport
import studio.conspect.cast.tv.live.session.TransportPolicy
import studio.conspect.cast.tv.live.session.VideoFormat
import uniffi.moq.MoqAudioFormat
import uniffi.moq.MoqAudioInit
import uniffi.moq.MoqBroadcastProducer
import uniffi.moq.MoqVideoProperties
import uniffi.moq.MoqDimensions
import uniffi.moq.MoqFrame
import uniffi.moq.MoqMediaProducer
import uniffi.moq.MoqRoute
import uniffi.moq.MoqVideoFormat
import uniffi.moq.MoqVideoHint
import uniffi.moq.MoqVideoInit

/**
 * What the publisher shows the user. [sending] is true ONLY when the engine itself says it is receiving
 * (moq-ingest status `state == "receiving"`), never because the local socket is open.
 */
internal data class PublishView(
    val leg: LegState,
    val sending: Boolean,
    val video: Boolean,
    val audio: Boolean,
    val tally: String,
    val quality: QualityDecision?,
    /** Smoothed round trip of the live leg (QUIC stats), ms, or null before the first reading. */
    val rttMs: Long? = null,
    /** The live leg is kept but nothing has been acknowledged for [AckWatch.SILENT_MS]: never shown as Sending. */
    val stalled: Boolean = false,
    /** The last lease was refused because another device holds the source ([OtherDevice]); cleared once live. */
    val otherDevice: Boolean = false,
    val videoConfigBlocked: Boolean = false,
)

/**
 * A lease refused 409 with no problem type: moq-ingest's IngestClaimReject::Conflict, another installation's live
 * session holds the source (multiview-moq ingest.rs claim: the same installation supersedes its own session instead,
 * silently). Our own redial is never this. Pure.
 */
internal object OtherDevice {
    fun of(f: LegFailure): Boolean = f is LegFailure.Busy && f.status == 409
}

/**
 * Publishes the phone's camera (H.264, Annex-B with inline SPS/PPS = AVC3) and mic (AAC-LC) to the engine over MoQ
 * (#1070 slice 2). Encoders are owned by the caller and keep running across redials; this class owns the network
 * leg: one single-use ticket per dial (`reconnect = false`), bounded backoff via [LegMachine], the engine status
 * poll for "Sending", adaptive bitrate from QUIC stats, and the 409/403/408/422 endings.
 *
 * Writes never block the encoder threads: [video]/[audio] hand a unit to the current producer or drop it.
 * Only the granted kinds are published (a lease granting only `camera` never gets an audio track).
 */
internal class MoqPublisher(
    private val leases: LeaseSource,
    private val tls: MoqTls,
    private val wantVideo: Boolean,
    private val wantAudio: Boolean,
    private val videoHint: () -> Pair<Int, Int>?,
    /** AVC3 (Annex-B, inline SPS/PPS; the default) or AVC1 (length-prefixed, with [videoConfig]'s avcC): the second
     *  is the alternative tried once when ingest refuses the first as unsupported (lead, #1070). */
    private val videoFormat: studio.conspect.cast.tv.live.session.VideoFormat = studio.conspect.cast.tv.live.session.VideoFormat.AVC3,
    /** The video encoder's avcC; publishing AVC1 waits for it. */
    private val videoConfig: () -> Avc1Config? = { null },
    /** AudioSpecificConfig from the AAC encoder; publishing waits for it when audio is wanted. */
    private val audioConfig: () -> ByteArray?,
    private val quality: LiveQualityController?,
    private val requestKeyframe: () -> Unit,
    private val applyQuality: (QualityDecision) -> Unit,
    private val onView: (PublishView) -> Unit,
    private val nowMs: () -> Long = SystemClock::elapsedRealtime,
    /** Diagnostic progress (no URLs or tickets): audio-config, lease, dialled, broadcast, tracks, announced,
     *  first-video, first-audio, engine-receiving. Each name is reported once. */
    private val stage: (String) -> Unit = {},
    /** Diagnostic redial timeline, every time (no URLs or tickets): "<name> <elapsed ms>" for lost:<kind>, retry:<ms>,
     *  dial, lease, dialled, announced, first-key. Splits a recovery into detection, backoff, lease, dial and key. */
    private val timeline: (String) -> Unit = {},
) {
    private val stagesSeen = java.util.Collections.synchronizedSet(HashSet<String>())
    private fun reached(name: String) { if (stagesSeen.add(name)) stage(name) }

    init { require(wantVideo || wantAudio) }

    /** Fault boundary: an unexpected throw in one job is logged and ends that job, never the process. */
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO +
        kotlinx.coroutines.CoroutineExceptionHandler { _, t -> studio.conspect.cast.tv.live.media.Faults.report("publish", t) })
    private val machine = LegMachine(TransportPolicy(listOf(Transport.MOQ)))
    private val lock = Any()
    private var leg: Leg? = null
    private class VideoOut(val producer: MoqMediaProducer, val avc1: Avc1Gate?) {
        var awaitingKey = true
        @Volatile var configBlocked = false
    }
    @Volatile private var videoOut: VideoOut? = null
    val videoConfigBlocked: Boolean get() = videoOut?.configBlocked == true
    @Volatile private var audioOut: MoqMediaProducer? = null
    @Volatile private var status: IngestStatus? = null
    @Volatile private var lastQuality: QualityDecision? = quality?.initial()
    private var audioSinceCut = 0
    /** Video units held back on a new leg until its first keyframe. */
    @Volatile var droppedBeforeKey = 0L
        private set
    /** Legs whose video began, each on a keyframe by construction. */
    @Volatile var legsStartingOnKey = 0L
        private set
    /**
     * Units handed to a live connection whose peer was acknowledging (any QUIC acknowledgement within
     * [AckWatch.SILENT_MS]). Units written while the peer was silent are counted in [unconfirmedVideo] /
     * [unconfirmedAudio] instead and moved here only if acknowledgements resume on the same connection.
     */
    @Volatile var sentVideo = 0L
        private set
    @Volatile var sentAudio = 0L
        private set
    /**
     * Written into a connection while [AckWatch] judged the peer silent (300 ms without acknowledged progress) and never
     * confirmed afterwards (lead: "sent, not confirmed"). It can only see what the watch sees: in run 51949868154 the
     * path-dead-2 cut was never judged silent (lone peer probes counted as replies), so units the receiver never got
     * stayed out of it. With acknowledged progress as the evidence, the same cut now counts here.
     */
    @Volatile var unconfirmedVideo = 0L
        private set
    @Volatile var unconfirmedAudio = 0L
        private set
    @Volatile private var peerSilent = false
    @Volatile private var otherDevice = false

    internal companion object {
        const val AUDIO_FRAMES_PER_GROUP = 5 // 5 x 1024 / 48 kHz = 107 ms

        /** What the catalog's video rendition is built from (tested against ingest's rules: [CatalogRulesTest]). */
        fun videoInit(format: VideoFormat, avcC: ByteArray?, hint: Pair<Int, Int>?) =
            MoqVideoInit(if (format == studio.conspect.cast.tv.live.session.VideoFormat.AVC1) MoqVideoFormat.AVC1 else MoqVideoFormat.AVC3,
                if (format == studio.conspect.cast.tv.live.session.VideoFormat.AVC1) checkNotNull(avcC) else ByteArray(0),
                hint = hint?.let { (w, h) -> MoqVideoHint(coded = MoqDimensions(w.toUInt(), h.toUInt())) })

        fun audioInit(asc: ByteArray) = MoqAudioInit(MoqAudioFormat.AAC, asc)

        fun sendingMedia(receiving: Boolean, blocked: Boolean, audio: Boolean) = receiving && (!blocked || audio)
    }
    private var pendingV = 0L
    private var pendingA = 0L
    /** Units with no open leg (dialling, redialling, ended): by design, never buffered stale. */
    @Volatile var droppedOffline = 0L
        private set
    /** Units an open leg failed to write: these are losses on a live link. */
    @Volatile var droppedWrite = 0L
        private set
    val droppedUnits: Long get() = droppedOffline + droppedWrite

    private inner class Leg(val lease: Lease, val moq: Moq, val broadcast: MoqBroadcastProducer) {
        val jobs = ArrayList<Job>()
        var video = false; var audio = false; var asc: ByteArray? = null
        var avc1: Avc1Config? = null
        fun close() {
            jobs.forEach { it.cancel() }
            runCatching { broadcast.finish() }
            runCatching { moq.close() }
            scope.launch { runCatching { leases.release(lease) } }
        }
    }

    fun start() = post(LegEvent.Start)

    /**
     * The clockwise turn (0/90/180/270) the receiver applies to make the sent pixels upright (hang catalog
     * `video.rotation`, moq-ingest: applied live on a catalog update, before the tile fit). The camera's buffers are
     * sent unrotated and un-mirrored; the phone's hold decides the turn (lead, run 51873903508: sideways house).
     */
    @Volatile var videoRotation: Int = 0
        private set

    fun rotate(degrees: Int) {
        val d = ((degrees % 360) + 360) % 360
        require(d % 90 == 0)
        if (d == videoRotation) return
        videoRotation = d
        synchronized(lock) { leg }?.let { applyRotation(it) }
    }

    private fun applyRotation(l: Leg) {
        if (!l.video) return
        runCatching { l.broadcast.setVideoProperties(MoqVideoProperties(rotation = videoRotation.toDouble())) }
            .onFailure { mark("rotation-refused ${it.javaClass.simpleName}") }
            .onSuccess { mark("rotation=$videoRotation") }
    }

    /** A held leg (auth, session ended, codec, takeover) was resolved by the owner: dial again. */
    fun resume() = post(LegEvent.Resume)

    /** The default network changed: a leg waiting to redial goes at once. */
    fun networkChanged() {
        mark("network")
        val retry = offline.also { offline = false } && heldRetry
        heldRetry = false
        post(LegEvent.NetworkChanged(nowMs()))
        if (retry) mark("retry-after-network")
    }
    /** A retry fell due while offline and was held for the network. */
    @Volatile private var heldRetry = false

    /**
     * Android reports no default network (lead, #1070): the live leg is down NOW, so the screen says Reconnecting
     * instead of "Sending" while units go into a dead connection. The redial waits for [networkChanged].
     */
    fun networkLost() {
        offline = true
        if (synchronized(lock) { leg == null }) return
        mark("network-lost")
        lost(LegFailure.Network("network lost"))
    }

    /** No default network: redial timers wait for [networkChanged] instead of dialling into nothing. */
    @Volatile private var offline = false

    /** Final. Called on user Stop, lock, background, permission loss. Never resumes. */
    fun stop() = post(LegEvent.Stop)

    /** Encoder thread. Never blocks: no producer = dropped. */
    fun video(u: EncodedUnit): Boolean {
        val out = videoOut ?: run { droppedOffline++; return false }
        when (out.avc1?.frame(u.avc1, u.key)) {
            Avc1Gate.Frame.INCOMPATIBLE -> {
                if (!out.configBlocked) { out.configBlocked = true; mark("video-config-changed"); view() }
                return false // Do not replace the track or CONNECT again. Audio can still flow.
            }
            Avc1Gate.Frame.WAIT_KEY -> { droppedBeforeKey++; return false }
            else -> Unit
        }
        if (out.awaitingKey) {
            if (!u.key) { droppedBeforeKey++; return false }
            out.awaitingKey = false
            legsStartingOnKey++
            mark("first-key")
        }
        return try {
            val payload = if (out.avc1 != null)
                studio.conspect.cast.tv.live.media.Avc1.frame(u.payload) else u.payload
            out.producer.writeFrame(MoqFrame(payload, u.ptsUs.toULong()))
            if (u.key && out.configBlocked) { out.configBlocked = false; view() }
            if (peerSilent) pendingV++ else sentVideo++
            reached("first-video")
            true
        } catch (e: Throwable) { droppedWrite++; fail(e); false }
    }

    fun audio(u: EncodedUnit) {
        val p = audioOut ?: run { droppedOffline++; return }
        try {
            p.writeFrame(MoqFrame(u.payload, u.ptsUs.toULong()))
            if (peerSilent) pendingA++ else sentAudio++
            reached("first-audio")
            // One group per ~100 ms (moq-interop.md publish rule 6): bounded latency, low per-group overhead.
            if (++audioSinceCut >= AUDIO_FRAMES_PER_GROUP) { audioSinceCut = 0; p.cut() }
        } catch (e: Throwable) { droppedWrite++; fail(e) }
    }

    private fun fail(e: Throwable) {
        if (synchronized(lock) { leg == null }) return
        scope.launch { lost(classifyMoq(e)) }
    }

    @Volatile private var rttMs: Long? = null

    private fun view() {
        val s = synchronized(lock) { machine.state }
        val st = status
        val stalled = peerStalled
        val blocked = videoConfigBlocked
        onView(PublishView(s, sendingMedia(s is LegState.Live && st?.receiving == true && !stalled, blocked, st?.audio == true),
            st?.video == true && !blocked, st?.audio == true,
            st?.tally ?: "unknown", lastQuality, rttMs, stalled, otherDevice, blocked))
    }

    private fun mark(name: String) = timeline("$name ${nowMs()}")

    private fun post(e: LegEvent) {
        if (e is LegEvent.Lost) mark("lost:${e.failure.javaClass.simpleName}")
        val effects = synchronized(lock) { machine.on(e) }
        val terminal = synchronized(lock) { machine.state.terminal }
        if (terminal || e is LegEvent.Lost) teardown()
        view()
        for (fx in effects) when (fx) {
            is LegEffect.Dial -> scope.launch { dial() }
            is LegEffect.ScheduleRetry -> scope.launch {
                mark("retry:${fx.delayMs}"); delay(fx.delayMs)
                // Offline: no dial loop; networkChanged redials from Reconnecting at once.
                if (offline) { heldRetry = true; mark("retry-held-offline") } else post(LegEvent.RetryDue(fx.attempt)) }
            LegEffect.Teardown -> teardown()
        }
        if (terminal) scope.launch { delay(2_000); scope.cancel() }
    }

    private fun teardown() {
        settlePending(confirmed = false)
        cancelHedge("teardown")
        val old = synchronized(lock) { leg.also { leg = null } }
        videoOut = null; audioOut = null
        status = null
        old?.close()
    }

    private fun lost(f: LegFailure) {
        if (synchronized(lock) { leg != null }) redials++
        post(LegEvent.Lost(f, nowMs()))
    }

    private suspend fun dial() {
        mark("dial")
        val asc = if (wantAudio) waitFor(5_000) { audioConfig() } else null
        if (wantAudio && asc == null) return lost(LegFailure.Codec("audio encoder produced no config"))
        if (asc != null) reached("audio-config")
        val avc1 = if (wantVideo && videoFormat == VideoFormat.AVC1) waitFor(5_000) { videoConfig() } else null
        if (wantVideo && videoFormat == VideoFormat.AVC1 && avc1 == null)
            return lost(LegFailure.Codec("video encoder produced no config"))
        val lease = try { leases.acquire() } catch (e: LeaseRefused) { otherDevice = OtherDevice.of(e.failure); view(); return lost(e.failure) }
            catch (e: Throwable) { return lost(LegFailure.Network(e.javaClass.simpleName)) }
        otherDevice = false
        reached("lease"); mark("lease")
        val grant = (leases as? EnginePublishLeases)?.lastGrant
        val video = wantVideo && (grant?.camera ?: true)
        val audio = wantAudio && (grant?.mic ?: true)
        if (!video && !audio) { runCatching { leases.release(lease) }; return lost(LegFailure.SessionAuth(403)) } // grant allows neither track: the supervisor gets a new grant
        val moq = try { dialMoq(lease.url, tls) } catch (e: Throwable) {
            runCatching { leases.release(lease) }; return lost(classifyMoq(e))
        }
        install(lease, moq, video, audio, asc, avc1, switching = false)
    }

    /** Broadcast, tracks and announce on a dialled connection, then make it the live leg. */
    private fun install(lease: Lease, moq: Moq, video: Boolean, audio: Boolean, asc: ByteArray?, avc1: Avc1Config?, switching: Boolean) {
        try {
            reached("dialled"); mark(if (switching) "switch-announce" else "dialled")
            val broadcast = moq.createBroadcast(lease.broadcast)
            reached("broadcast")
            val v = if (video) broadcast.publishVideo(videoInit(videoFormat, avc1?.avcC,
                avc1?.let { it.width to it.height } ?: videoHint())) else null
            // Publisher max age (TRACK_INFO "Publisher Max Age", the ceiling on any subscriber's max_age): moq-ffi
            // 0.4.27 publishVideo/publishAudio accept the track with hang's container track_info, max_age = 30 s
            // (hang 0.21.24 container::MAX_AGE; moq-net's own default is 5 s), and the Init structs expose no field to
            // change it. 30 s is above anything the engine asks for (up to ~1.5 s), so the app leaves it.
            val a = if (audio) broadcast.publishAudio(audioInit(checkNotNull(asc))) else null
            reached("tracks")
            if (video) runCatching { broadcast.setVideoProperties(MoqVideoProperties(rotation = videoRotation.toDouble())) }
            broadcast.announce(MoqRoute())
            reached("announced"); mark("announced")
            val l = Leg(lease, moq, broadcast)
            l.video = video; l.audio = audio; l.asc = asc; l.avc1 = avc1
            var old: Leg? = null
            val accepted = synchronized(lock) {
                if (switching) {
                    // Only over the stalled live leg it replaces (whose ingest session the claim just superseded).
                    if (machine.state !is LegState.Live || leg == null) false else { old = leg; leg = l; true }
                } else if (machine.state !is LegState.Connecting || leg != null) false else { leg = l; true }
            }
            if (!accepted) { l.close(); return }
            if (switching) {
                // The old leg's units written during the stall were never acknowledged.
                settlePending(confirmed = false)
                peerStalled = false
                status = null
                stallSwitches++
                old?.close()
                mark("switched")
            }
            audioSinceCut = 0
            videoOut = v?.let { VideoOut(it, avc1?.let(::Avc1Gate)) }; audioOut = a
            requestKeyframe() // every new session starts at an IDR with SPS/PPS
            if (!switching) post(LegEvent.Flowing(nowMs())) // transport up; "Sending" still waits for the engine's own status
            else view()
            l.jobs += scope.launch { watchClosed(l) }
            l.jobs += scope.launch { watchAcks(l) }
            l.jobs += scope.launch { pollStatus(l) }
            if (quality != null) l.jobs += scope.launch { adapt(l) }
        } catch (e: Throwable) {
            runCatching { moq.close() }; runCatching { leases.release(lease) }
            lost(classifyMoq(e))
        }
    }

    /** Units written while the peer was silent: confirmed if it acknowledges again, else unconfirmed for good. */
    @Synchronized private fun settlePending(confirmed: Boolean) {
        if (confirmed) { sentVideo += pendingV; sentAudio += pendingA }
        else { unconfirmedVideo += pendingV; unconfirmedAudio += pendingA }
        pendingV = 0; pendingA = 0
        peerSilent = false
    }

    /** The screen's truth: the live leg is kept, but nothing came back for [AckWatch.SILENT_MS]. */
    @Volatile private var peerStalled = false
    @Volatile private var hedge: Job? = null
    /** Stalls seen, stalls that recovered on the same connection, and switches to a new leg after a long stall. */
    @Volatile var stalls = 0L
        private set
    /** Steps where peer packets arrived but the RTT did not move, over every leg ([AckWatch.unprovenSteps]; lead: the
     *  false-alarm risk of the RTT rule, counted outside the cuts by the emulator). */
    @Volatile var unprovenSteps = 0L
        private set
    @Volatile var stallsRecovered = 0L
        private set
    @Volatile var stallSwitches = 0L
        private set
    /** Live legs lost (each one a redial): the 2 s dead-path cut must add none. */
    @Volatile var redials = 0L
        private set

    /**
     * A silent path (lead, #1070): showing the truth and dropping the connection are separate decisions. Every 250 ms
     * the connection's received-packet count is read.
     * - Sending with nothing back for 300 ms: units are counted unconfirmed until acks return.
     * - [AckWatch.SILENT_MS]: the screen leaves "Sending" (stalled) and the leg is KEPT: a cell handover often resumes
     *   on the same QUIC connection, with a backlog the engine still takes up to 2 s late. A fresh lease is fetched
     *   now (an HTTP request, not a claim), so a switch later costs only the QUIC dial.
     * - Acks return: back to Sending, no redial; the warm lease is released unused.
     * - Still silent at [StallPolicy.SWITCH_MS]: switch. moq-ingest supersedes the old leg the moment the new
     *   CONNECT claims its ticket (ingest.rs IngestHub::claim, same identity, no close code), so no parallel dial can
     *   race the old one without killing it; the switch is make-then-break at the claim. The new leg inherits the
     *   session slot; the reservation never refuses the same identity.
     */
    private suspend fun watchAcks(l: Leg) {
        val w = AckWatch()
        var stalledAt = -1L
        while (synchronized(lock) { leg === l }) {
            // 100 ms steps (lead, run 775f24d0: path-dead-20 left Sending 2022 ms after the cut; the last reply was heard
            // in the step that saw the cut, and a 250 ms grid added up to a step to the 1.25 s silence). The silence
            // threshold is unchanged, so a finer grid cannot turn a healthy gap into a stall.
            delay(AckWatch.STEP_MS)
            val st = runCatching { l.moq.session.stats() }.getOrNull() ?: continue
            val now = nowMs()
            val before = w.unprovenSteps
            val verdict = w.sample(st.packetsSent?.toLong(), st.packetsReceived?.toLong(), now, rttUs = st.rttUs?.toLong())
            unprovenSteps += w.unprovenSteps - before
            when (StallPolicy.on(verdict, peerSilent, peerStalled)) {
                StallPolicy.Action.NONE -> {}
                // Lead (run 51949868154, path-dead-2 missed): the steps are marked at every silence window, not only at
                // a stall, so a missed cut shows what the watch saw.
                StallPolicy.Action.CONFIRM -> { mark("ack-steps:${w.recent.joinToString(";")}"); settlePending(confirmed = true) }
                StallPolicy.Action.RECOVER -> {
                    settlePending(confirmed = true)
                    peerStalled = false; stalledAt = -1; stallsRecovered++; mark("stall-recovered"); dropWarmLease(); view()
                }
                StallPolicy.Action.HOLD_UNCONFIRMED -> { peerSilent = true; mark("silent") }
                StallPolicy.Action.STALL -> {
                    peerStalled = true; stalledAt = now; stalls++; mark("stalled"); mark("ack-steps:${w.recent.joinToString(";")}"); view(); warmLease()
                }
            }
            if (peerStalled && stalledAt >= 0 && StallPolicy.switchNow(now - stalledAt + AckWatch.SILENT_MS, offline)) {
                mark("stall-switch")
                return switchLeg(l)
            }
        }
    }

    @Volatile private var warm: Lease? = null

    private fun warmLease() {
        if (hedge?.isActive == true || warm != null || offline) return
        hedge = scope.launch {
            mark("warm-lease")
            warm = runCatching { leases.acquire() }.getOrNull()
        }
    }

    private fun dropWarmLease() {
        hedge?.cancel(); hedge = null
        warm?.let { w -> warm = null; scope.launch { runCatching { leases.release(w) } } }
    }

    private fun cancelHedge(why: String) {
        if (hedge?.isActive == true) mark("warm-cancel:$why")
        dropWarmLease()
    }

    /** The old leg has been silent past the switch point: dial on the warm lease (or a fresh one) and install. */
    private suspend fun switchLeg(l: Leg) {
        val ready = warm.also { warm = null }
        hedge?.cancel(); hedge = null
        // Leg loss is the ordinary path from here: the machine redials (and uses no warm lease) if this fails.
        val lease = ready?.takeIf { leaseFresh(it) } ?: run { ready?.let { runCatching { leases.release(it) } }; null }
        if (lease == null) { lost(LegFailure.Network("no acknowledgements")); return }
        val moq = try { dialMoq(lease.url, tls) } catch (e: Throwable) {
            runCatching { leases.release(lease) }; lost(LegFailure.Network("no acknowledgements")); return
        }
        if (synchronized(lock) { leg !== l }) { runCatching { moq.close() }; runCatching { leases.release(lease) }; return }
        install(lease, moq, l.video, l.audio, l.asc, videoConfig().takeIf { videoFormat == VideoFormat.AVC1 } ?: l.avc1, switching = true)
    }

    private fun leaseFresh(l: Lease) = nowMs() < l.requestStartedMs + l.expiresInMs - 2_000

    private object Backoff { fun ms(attempt: Int) = minOf(4_000L, 500L shl minOf(attempt, 3)) }

    private suspend fun watchClosed(l: Leg) {
        val failure = try { l.moq.session.closed(); null } catch (e: Throwable) { classifyMoq(e) }
        if (synchronized(lock) { leg !== l }) return
        // One status read decides why it ended (taken over, revoked, expired, refused) before any redial.
        val ended = (leases as? EnginePublishLeases)?.let { runCatching { it.status(l.lease) }.getOrNull() }
        lost(ended?.endFailure() ?: failure ?: LegFailure.Network("closed"))
    }

    private suspend fun pollStatus(l: Leg) {
        val src = leases as? EnginePublishLeases ?: return
        var misses = 0
        while (synchronized(lock) { leg === l }) {
            val s = runCatching { src.status(l.lease) }.getOrNull()
            val rtt = runCatching { l.moq.session.stats().rttUs?.toLong()?.div(1000) }.getOrNull()
            val rttChanged = rtt != null && (rttMs == null || kotlin.math.abs(rtt - rttMs!!) >= 5)
            if (rtt != null) rttMs = rtt
            if (s != null) {
                misses = 0
                val changed = s.receiving != status?.receiving || s.tally != status?.tally || s.video != status?.video || s.audio != status?.audio
                status = s
                if (s.receiving) reached("engine-receiving")
                s.endFailure()?.let { if (it.hold != null) { lost(it); return } }
                if (changed || rttChanged) view()
            } else if (++misses == 3 && status?.receiving == true) {
                status = status?.copy(state = "unknown") // stop claiming "Sending" without the engine's word
                view()
            }
            delay(1_000)
        }
    }

    private suspend fun adapt(l: Leg) {
        val c = checkNotNull(quality)
        while (synchronized(lock) { leg === l }) {
            delay(1_000)
            val st = runCatching { l.moq.session.stats() }.getOrNull() ?: continue
            val d = c.update(LinkSample(st.estimatedSendRateBps?.toLong(), st.rttUs?.toLong(),
                st.packetsSent?.toLong(), st.packetsLost?.toLong()))
            if (d.reason != QualityDecision.Reason.HOLD) { lastQuality = d; applyQuality(d); view() }
        }
    }

    private suspend fun <T> waitFor(ms: Long, get: () -> T?): T? {
        val end = nowMs() + ms
        while (nowMs() < end) { get()?.let { return it }; delay(20) }
        return get()
    }

}

/**
 * What one [AckWatch] verdict does to a live leg (lead, #1070), pure. A stall never closes the connection: it
 * changes what the screen says and starts a parallel dial; acks returning undo it with no redial.
 */
internal object StallPolicy {
    enum class Action { NONE, CONFIRM, RECOVER, HOLD_UNCONFIRMED, STALL }
    /**
     * Silence after which the old leg is given up and a new one dialled (its claim supersedes the old one at once).
     * Above a cell handover's 1-3 s, below QUIC's idle timeout; a 2 s cut never switches.
     */
    const val SWITCH_MS = 5_000L
    fun switchNow(silentMs: Long, offline: Boolean) = !offline && silentMs >= SWITCH_MS
    fun on(v: AckWatch.Verdict, silent: Boolean, stalled: Boolean): Action = when (v) {
        AckWatch.Verdict.OK -> when { stalled -> Action.RECOVER; silent -> Action.CONFIRM; else -> Action.NONE }
        AckWatch.Verdict.SILENT -> if (silent) Action.NONE else Action.HOLD_UNCONFIRMED
        AckWatch.Verdict.DEAD -> if (stalled) Action.NONE else Action.STALL
    }
}

/**
 * Peer liveness from QUIC counters, pure. OK: the peer acknowledged progress since the last sample, or we sent
 * nothing. SILENT: we sent and nothing was acknowledged since [silentSinceMs] (over 300 ms: a normal ACK delay is
 * 25 ms plus the round trip). DEAD: silent for [SILENT_MS] while sending.
 *
 * What counts as acknowledged progress (lead, run 51949868154: path-dead-2 was never noticed; the cut drops only our
 * direction, so the receiver's own probes kept arriving and "a packet came back" restarted the clock). The stats give
 * no acked-packet or in-flight count (moq-ffi 0.4.27 MoqSessionStats: rtt, send-rate estimate, bytes and packets
 * sent/received/lost). An ACK that acknowledges NEW packets is what moves the smoothed RTT (a sample is taken only
 * when the largest acknowledged packet advances) or declares losses; a peer probe or PING while it hears nothing
 * moves neither. So heard = a peer packet arrived AND the RTT (microseconds) changed.
 *
 * Arrivals alone never count, however many (lead, on 7bb6e246): keep-alives and probes prove nothing about our
 * direction. Return media is no exception and cannot inflate these counters anyway: [MoqReturnPlayer] dials its own
 * session on its own lease. Declared losses do not count either: a time-threshold loss can be declared after the
 * last ACK without any new one.
 *
 * Until the RTT has moved once on this connection (no RTT yet, or the transport's initial default before its first
 * sample) any peer packet counts, as before: a fresh connection is never declared dead on a value that cannot move yet.
 */
internal class AckWatch {
    enum class Verdict { OK, SILENT, DEAD }
    private var sent = -1L
    private var received = -1L
    private var silentSinceMs = -1L
    /** The last sample at which the peer had been heard: silence is measured from there, not from the first silent
     * sample a step later (run 51856589238: 2593 ms to leave Sending on a 2 s budget). */
    private var lastHeardMs = -1L
    /** Packets sent as of the last time the peer was heard: anything beyond is owed a reply. */
    private var sentAtHeard = -1L

    /** The last samples as "sentDelta/receivedDelta" (diagnostics: what the watch saw before a stall). */
    val recent = ArrayDeque<String>()

    private var lastRtt: Long? = null
    /** The RTT has moved at least once on this connection: from here on only its movement is evidence. */
    private var rttLive = false
    /** Steps where peer packets arrived but the RTT did not move, after it went live (diagnostics: false-alarm risk). */
    var unprovenSteps = 0L
        private set

    fun sample(packetsSent: Long?, packetsReceived: Long?, nowMs: Long, rttUs: Long? = null): Verdict {
        if (packetsSent == null || packetsReceived == null) return Verdict.OK
        val got = if (received >= 0) packetsReceived - received else 0
        val rttMoved = rttUs != null && lastRtt != null && rttUs != lastRtt
        if (rttMoved) rttLive = true
        val arrived = received >= 0 && packetsReceived > received
        val proven = rttLive && rttUs != null
        if (proven && arrived && !rttMoved) unprovenSteps++
        if (sent >= 0) {
            // "sent/received" and, once the RTT is live, "+" when it moved (an ACK of new packets) or "!" when not.
            recent.addLast("${packetsSent - sent}/$got" + if (!proven || got == 0L) "" else if (rttMoved) "+" else "!")
            if (recent.size > 20) recent.removeFirst()
        }
        val heard = arrived && (!proven || rttMoved)
        sent = packetsSent; received = packetsReceived
        if (rttUs != null) lastRtt = rttUs
        // A reply is owed while anything was sent since the peer was last heard. Run 51862616491 (path-dead-5,
        // 2136 ms): a dead path fills QUIC's congestion window, the sender then STOPS sending new packets, and
        // "nothing sent this step" used to restart the silence clock. Only a quiet sender with nothing outstanding
        // since the last reply owes no reply.
        val owed = sentAtHeard >= 0 && packetsSent > sentAtHeard
        if (heard || !owed || lastHeardMs < 0) { lastHeardMs = nowMs; sentAtHeard = packetsSent; silentSinceMs = -1; return Verdict.OK }
        if (silentSinceMs < 0) silentSinceMs = lastHeardMs
        val silent = nowMs - silentSinceMs
        return when {
            silent >= SILENT_MS -> Verdict.DEAD
            silent >= 300 -> Verdict.SILENT
            else -> Verdict.OK
        }
    }

    /** 1.25 s of total silence while sending, measured from the last sample that heard the peer (an ACK is due
     * every couple of packets). Worst case from the cut: the last reply heard up to one RTT plus one [STEP_MS] after
     * it, then [SILENT_MS], then the view's post: about 1.25 + 0.1 + RTT + post, inside the 2 s lead asked for. */
    companion object { const val SILENT_MS = 1_250L; const val STEP_MS = 100L }
}
