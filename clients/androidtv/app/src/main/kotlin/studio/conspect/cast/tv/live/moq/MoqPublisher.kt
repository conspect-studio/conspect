package studio.conspect.cast.tv.live.moq

import android.os.SystemClock
import dev.moq.Moq
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import studio.conspect.cast.tv.live.adapt.LinkSample
import studio.conspect.cast.tv.live.adapt.LiveQualityController
import studio.conspect.cast.tv.live.adapt.QualityDecision
import studio.conspect.cast.tv.live.media.EncodedUnit
import studio.conspect.cast.tv.live.session.EnginePublishLeases
import studio.conspect.cast.tv.live.session.IngestStatus
import studio.conspect.cast.tv.live.session.Lease
import studio.conspect.cast.tv.live.session.LeaseRefused
import studio.conspect.cast.tv.live.session.LeaseSource
import studio.conspect.cast.tv.live.session.LiveSupervisor
import studio.conspect.cast.tv.live.session.LegEffect
import studio.conspect.cast.tv.live.session.LegEvent
import studio.conspect.cast.tv.live.session.LegFailure
import studio.conspect.cast.tv.live.session.LegMachine
import studio.conspect.cast.tv.live.session.LegState
import studio.conspect.cast.tv.live.session.Transport
import studio.conspect.cast.tv.live.session.TransportPolicy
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
    val sequence: Long,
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
 * poll for "Sending", and the 409/403/408/422 endings. The optional QUIC quality controller is not wired
 * into the production rig.
 *
 * Writes never block the encoder threads: [video]/[audio] hand a unit to the current producer or drop it.
 * Only the granted kinds are published (a lease granting only `camera` never gets an audio track).
 */
internal class MoqPublisher(
    private val leases: LeaseSource,
    private val tls: MoqTls,
    private val wantVideo: Boolean,
    private val wantAudio: Boolean,
    private val videoHint: Pair<Int, Int>?,
    /** AVC3 (Annex-B, inline SPS/PPS; the default) or AVC1 (length-prefixed, with [videoConfig]'s avcC): the second
     *  is the alternative tried once when ingest refuses the first as unsupported (lead, #1070). */
    private val videoFormat: studio.conspect.cast.tv.live.session.VideoFormat = studio.conspect.cast.tv.live.session.VideoFormat.AVC3,
    /** The video encoder's avcC; publishing AVC1 waits for it. */
    private val videoConfig: () -> ByteArray? = { null },
    /** AudioSpecificConfig from the AAC encoder; publishing waits for it when audio is wanted. With none, the picture
     *  goes alone (#1081). Limitation: a config that appears later does not add sound to that leg, and nothing redials
     *  for it; sound returns with the next new leg (a redial, a stall switch or a new publisher). */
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
    dispatcher: CoroutineDispatcher = Dispatchers.IO,
    private val currentSize: () -> Pair<Int, Int>? = { videoHint },
    /** One connection per lease URL; a test gives its own. */
    private val connect: suspend (String, MoqTls) -> Moq = { url, t -> dialMoq(url, t) },
) {
    private val stagesSeen = java.util.Collections.synchronizedSet(HashSet<String>())
    private fun reached(name: String) { if (stagesSeen.add(name)) stage(name) }

    init { require(wantVideo || wantAudio) }

    /** Fault boundary: an unexpected throw in one job is logged and ends that job, never the process. */
    private val scope = CoroutineScope(SupervisorJob() + dispatcher +
        kotlinx.coroutines.CoroutineExceptionHandler { _, t -> studio.conspect.cast.tv.live.media.Faults.report("publish", t) })
    private val machine = LegMachine(TransportPolicy(listOf(Transport.MOQ)))
    private val lock = Any()
    // A single snapshot gives the encoder both the producer and the leg that owns any write failure.
    @Volatile private var leg: Leg? = null
    /** The engine's view of [leg], never of an earlier one: written under [lock], by the leg it is about. */
    @Volatile private var status: IngestStatus? = null
    @Volatile private var lastQuality: QualityDecision? = quality?.initial()
    /** A dial already waited for the AAC config in vain: later dials do not hold the picture for it again. */
    @Volatile private var audioConfigMissed = false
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
     * stayed out of it. With acknowledged progress as the evidence, the same cut now counts here. Successful writes
     * that return after their leg retired also count here: they can no longer be confirmed by a live watcher.
     */
    @Volatile var unconfirmedVideo = 0L
        private set
    @Volatile var unconfirmedAudio = 0L
        private set
    private val usesDescription = videoFormat == studio.conspect.cast.tv.live.session.VideoFormat.AVC1
    @Volatile private var otherDevice = false

    internal companion object {
        const val AUDIO_FRAMES_PER_GROUP = 5 // 5 x 1024 / 48 kHz = 107 ms

        /** What the catalog's video rendition is built from (tested against ingest's rules: [CatalogRulesTest]). */
        fun videoInit(format: studio.conspect.cast.tv.live.session.VideoFormat, avcC: ByteArray?, hint: Pair<Int, Int>?) =
            MoqVideoInit(if (format == studio.conspect.cast.tv.live.session.VideoFormat.AVC1) MoqVideoFormat.AVC1 else MoqVideoFormat.AVC3,
                if (format == studio.conspect.cast.tv.live.session.VideoFormat.AVC1) checkNotNull(avcC) else ByteArray(0),
                hint = hint?.let { (w, h) -> MoqVideoHint(coded = MoqDimensions(w.toUInt(), h.toUInt())) })

        fun audioInit(asc: ByteArray) = MoqAudioInit(MoqAudioFormat.AAC, asc)
    }
    /** Units with no open leg (dialling, redialling, ended): by design, never buffered stale. */
    @Volatile var droppedOffline = 0L
        private set
    /** Units an open leg failed to write: these are losses on a live link. */
    @Volatile var droppedWrite = 0L
        private set
    val droppedUnits: Long get() = droppedOffline + droppedWrite

    private inner class Leg(
        val lease: Lease, val moq: Moq, val broadcast: MoqBroadcastProducer,
        val videoOut: MoqMediaProducer?, val audioOut: MoqMediaProducer?, val audio: Boolean, val asc: ByteArray?,
        val description: ByteArray?, val hint: Pair<Int, Int>?,
    ) {
        fun obsolete(): Boolean {
            val previous = description ?: return false
            // No encoder (or no CSD yet) is not a resize. Keep the audio leg alive.
            val active = videoConfig() ?: return false
            return !previous.contentEquals(active)
        }
        var hedge: Hedge? = null // under lock
        // Read and written under lock; no acknowledgement or pending write belongs to another leg.
        var peerStalled = false
        var peerSilent = false
        var pendingV = 0L
        var pendingA = 0L
        // A write can fail as soon as this leg is visible. close() must see every job even before start().
        val jobs = listOfNotNull(
            scope.launch(start = CoroutineStart.LAZY) { watchClosed(this@Leg) },
            scope.launch(start = CoroutineStart.LAZY) { watchAcks(this@Leg) },
            scope.launch(start = CoroutineStart.LAZY) { pollStatus(this@Leg) },
            if (quality != null) scope.launch(start = CoroutineStart.LAZY) { adapt(this@Leg) } else null,
        )
        val video = videoOut != null
        // An old write cannot open the new leg's IDR gate or advance its audio group.
        @Volatile var awaitingKey = true
        var audioSinceCut = 0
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
    /** [sourceConfig] is the configuration of the encoder that emitted this unit, not the current encoder. */
    fun video(u: EncodedUnit, sourceConfig: ByteArray? = null) {
        val l = leg
        val p = l?.videoOut ?: run { droppedOffline++; return }
        // The handoff can deliver the new encoder's IDR before it becomes current. Never strip
        // SPS/PPS against another catalog. No jobs or queues per frame.
        if (usesDescription && (sourceConfig == null || !sourceConfig.contentEquals(l.description))) {
            droppedOffline++; return
        }
        if (l.awaitingKey) {
            if (!u.key) { droppedBeforeKey++; return }
            l.awaitingKey = false
            legsStartingOnKey++
            mark("first-key")
        }
        try {
            val payload = if (videoFormat == studio.conspect.cast.tv.live.session.VideoFormat.AVC1)
                studio.conspect.cast.tv.live.media.Avc1.frame(u.payload) else u.payload
            p.writeFrame(MoqFrame(payload, u.ptsUs.toULong()))
            accountWrite(l, video = true)
            reached("first-video")
        } catch (e: Throwable) { droppedWrite++; fail(l, e) }
    }

    fun audio(u: EncodedUnit) {
        val l = leg
        val p = l?.audioOut ?: run { droppedOffline++; return }
        try {
            p.writeFrame(MoqFrame(u.payload, u.ptsUs.toULong()))
            accountWrite(l, video = false)
            reached("first-audio")
            // One group per ~100 ms (moq-interop.md publish rule 6): bounded latency, low per-group overhead.
            if (++l.audioSinceCut >= AUDIO_FRAMES_PER_GROUP) { l.audioSinceCut = 0; p.cut() }
        } catch (e: Throwable) { droppedWrite++; fail(l, e) }
    }

    // The producer call stays outside the lock. Its result can arrive after a loss or a warm switch.
    private fun accountWrite(l: Leg, video: Boolean) = synchronized(lock) {
        if (leg !== l) {
            if (video) unconfirmedVideo++ else unconfirmedAudio++
        } else if (l.peerSilent) {
            if (video) l.pendingV++ else l.pendingA++
        } else {
            if (video) sentVideo++ else sentAudio++
        }
    }

    private fun fail(from: Leg, e: Throwable) {
        scope.launch { lost(classifyMoq(e), from = from) }
    }

    @Volatile private var rttMs: Long? = null

    private var viewSequence = 0L // under lock

    private fun view() {
        val snapshot = synchronized(lock) {
            val s = machine.state
            val st = status
            val stalled = leg?.peerStalled == true
            PublishView(++viewSequence, s, s is LegState.Live && st?.receiving == true && !stalled,
                st?.video == true, st?.audio == true, st?.tally ?: "unknown", lastQuality, rttMs, stalled, otherDevice)
        }
        onView(snapshot)
    }

    private fun mark(name: String) = timeline("$name ${nowMs()}")

    /**
     * [from]: the leg [e] is about. The event is dropped when that leg is no longer the live one, decided in the same
     * step that applies it. That step also takes the lost leg out, so the closing below, however late it runs, never
     * reaches a leg installed since.
     */
    private fun post(e: LegEvent, from: Leg? = null) {
        var terminal = false
        var ended: Leg? = null
        val effects = synchronized(lock) {
            if (from != null && leg !== from) return
            if (e is LegEvent.Lost && leg != null) redials++
            machine.on(e).also {
                terminal = machine.state.terminal
                if (terminal || e is LegEvent.Lost) {
                    ended = leg
                    ended?.let { settlePending(it, confirmed = false) }
                    leg = null; status = null
                }
            }
        }
        if (e is LegEvent.Lost) mark("lost:${e.failure.javaClass.simpleName}")
        if (terminal || e is LegEvent.Lost) teardown(ended)
        view()
        for (fx in effects) when (fx) {
            is LegEffect.Dial -> scope.launch { dial() }
            is LegEffect.ScheduleRetry -> scope.launch {
                mark("retry:${fx.delayMs}"); delay(fx.delayMs)
                // Offline: no dial loop; networkChanged redials from Reconnecting at once.
                if (offline) { heldRetry = true; mark("retry-held-offline") } else post(LegEvent.RetryDue(fx.attempt)) }
            LegEffect.Teardown -> Unit // only Lost and Stop ask for it: done above
        }
        if (terminal) scope.launch { delay(2_000); scope.cancel() }
    }

    private fun teardown(old: Leg?) {
        if (old != null) dropWarmLease(old, "teardown")
        old?.close()
    }

    private fun lost(f: LegFailure, from: Leg? = null) = post(LegEvent.Lost(f, nowMs()), from)

    private suspend fun dial() {
        mark("dial")
        val asc = if (wantAudio) waitFor(if (audioConfigMissed && wantVideo) 0 else 5_000) { audioConfig() } else null
        audioConfigMissed = wantAudio && asc == null
        if (audioConfigMissed && !wantVideo) return lost(LegFailure.Codec(LiveSupervisor.NO_AUDIO_CONFIG))
        if (asc != null) reached("audio-config")
        val avcC = if (wantVideo && videoFormat == studio.conspect.cast.tv.live.session.VideoFormat.AVC1) waitFor(5_000) { videoConfig() } else null
        if (wantVideo && videoFormat == studio.conspect.cast.tv.live.session.VideoFormat.AVC1 && avcC == null)
            return lost(LegFailure.Codec("video encoder produced no config"))
        val lease = try { leases.acquire() } catch (e: LeaseRefused) { otherDevice = OtherDevice.of(e.failure); view(); return lost(e.failure) }
            catch (e: Throwable) { return lost(LegFailure.Network(e.javaClass.simpleName)) }
        otherDevice = false
        reached("lease"); mark("lease")
        val grant = (leases as? EnginePublishLeases)?.lastGrant
        val video = wantVideo && (grant?.camera ?: true)
        val audio = wantAudio && (grant?.mic ?: true)
        if (!video && !audio) { runCatching { leases.release(lease) }; return lost(LegFailure.SessionAuth(403)) } // grant allows neither track: the supervisor gets a new grant
        if (!video && asc == null) { runCatching { leases.release(lease) }; return lost(LegFailure.Codec(LiveSupervisor.NO_AUDIO_CONFIG)) }
        val moq = try { connect(lease.url, tls) } catch (e: Throwable) {
            runCatching { leases.release(lease) }; return lost(classifyMoq(e))
        }
        install(lease, moq, video, audio, asc, replacing = null)
    }

    /** Broadcast, tracks and announce on a dialled connection, then make it the live leg. */
    private fun install(lease: Lease, moq: Moq, video: Boolean, audio: Boolean, asc: ByteArray?, replacing: Leg?) {
        val switching = replacing != null
        var owner = replacing
        try {
            reached("dialled"); mark(if (switching) "switch-announce" else "dialled")
            val broadcast = moq.createBroadcast(lease.broadcast)
            reached("broadcast")
            // Snapshot after connect, including on a warm switch. No publisher-wide dial cache.
            val activeHint = if (video && usesDescription) currentSize() else videoHint
            val activeDescription = if (video && usesDescription) videoConfig() else null
            // If video is temporarily absent, a stalled leg can still recover audio with its
            // last catalog. Only units that match that catalog can use its video track.
            val description = (activeDescription ?: replacing?.description)?.copyOf()
            val hint = if (activeDescription == null && description != null) replacing?.hint else activeHint
            if (video && usesDescription && (description == null ||
                    (activeDescription != null && activeHint != currentSize()))) {
                runCatching { broadcast.finish() }
                runCatching { moq.close() }; runCatching { leases.release(lease) }
                return lost(LegFailure.Network("video configuration changed"), from = replacing)
            }
            val v = if (video) broadcast.publishVideo(videoInit(videoFormat, description, hint)) else null
            // Publisher max age (TRACK_INFO "Publisher Max Age", the ceiling on any subscriber's max_age): moq-ffi
            // 0.4.27 publishVideo/publishAudio accept the track with hang's container track_info, max_age = 30 s
            // (hang 0.21.24 container::MAX_AGE; moq-net's own default is 5 s), and the Init structs expose no field to
            // change it. 30 s is above anything the engine asks for (up to ~1.5 s), so the app leaves it.
            val a = if (audio && asc != null) broadcast.publishAudio(audioInit(asc)) else null
            reached("tracks")
            if (video) runCatching { broadcast.setVideoProperties(MoqVideoProperties(rotation = videoRotation.toDouble())) }
            broadcast.announce(MoqRoute())
            reached("announced"); mark("announced")
            val l = Leg(lease, moq, broadcast, v, a, audio, asc, description, hint)
            val accepted = synchronized(lock) {
                if (replacing != null) {
                    // Only over the stalled live leg it replaces (whose ingest session the claim just superseded).
                    if (machine.state !is LegState.Live || leg !== replacing) false else {
                        settlePending(replacing, confirmed = false)
                        status = null; leg = l; true
                    }
                } else if (machine.state !is LegState.Connecting || leg != null) false else { leg = l; true }
            }
            if (!accepted) { l.close(); return }
            owner = l
            if (replacing != null) {
                stallSwitches++
                replacing.close()
                mark("switched")
            }
            requestKeyframe() // every new session starts at an IDR with SPS/PPS
            if (!switching) post(LegEvent.Flowing(nowMs()), from = l) // transport up; "Sending" still waits for the engine's own status
            else view()
            l.jobs.forEach { it.start() }
        } catch (e: Throwable) {
            runCatching { moq.close() }; runCatching { leases.release(lease) }
            lost(classifyMoq(e), from = owner)
        }
    }

    /** Units written while the peer was silent: confirmed if it acknowledges again, else unconfirmed for good. */
    private fun settlePending(l: Leg, confirmed: Boolean) {
        // Caller holds lock: confirmation and retirement must be ordered with encoder results.
        if (confirmed) { sentVideo += l.pendingV; sentAudio += l.pendingA }
        else { unconfirmedVideo += l.pendingV; unconfirmedAudio += l.pendingA }
        l.pendingV = 0; l.pendingA = 0
        l.peerSilent = false
    }

    /** The screen's truth: the live leg is kept, but nothing came back for [AckWatch.SILENT_MS]. */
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
            if (leg !== l) return
            // A real resize needs a fresh catalog. A normal redial briefly interrupts audio too.
            if (l.obsolete()) return lost(LegFailure.Network("video configuration changed"), from = l)
            val st = runCatching { l.moq.session.stats() }.getOrNull() ?: continue
            val now = nowMs()
            val before = w.unprovenSteps
            val verdict = w.sample(st.packetsSent?.toLong(), st.packetsReceived?.toLong(), now, rttUs = st.rttUs?.toLong())
            val action = synchronized(lock) {
                if (leg !== l) return // Cancellation does not interrupt a synchronous stats read.
                unprovenSteps += w.unprovenSteps - before
                StallPolicy.on(verdict, l.peerSilent, l.peerStalled).also {
                    when (it) {
                        StallPolicy.Action.NONE -> Unit
                        StallPolicy.Action.CONFIRM -> settlePending(l, confirmed = true)
                        StallPolicy.Action.RECOVER -> {
                            settlePending(l, confirmed = true)
                            l.peerStalled = false; stalledAt = -1; stallsRecovered++
                        }
                        StallPolicy.Action.HOLD_UNCONFIRMED -> l.peerSilent = true
                        StallPolicy.Action.STALL -> { l.peerStalled = true; stalledAt = now; stalls++ }
                    }
                }
            }
            when (action) {
                StallPolicy.Action.NONE -> {}
                // Lead (run 51949868154, path-dead-2 missed): the steps are marked at every silence window, not only at
                // a stall, so a missed cut shows what the watch saw.
                StallPolicy.Action.CONFIRM -> mark("ack-steps:${w.recent.joinToString(";")}")
                StallPolicy.Action.RECOVER -> {
                    dropWarmLease(l)
                    mark("stall-recovered"); view()
                }
                StallPolicy.Action.HOLD_UNCONFIRMED -> mark("silent")
                StallPolicy.Action.STALL -> {
                    mark("stalled"); mark("ack-steps:${w.recent.joinToString(";")}"); view(); warmLease(l)
                }
            }
            if (stalledAt >= 0 && leg === l && StallPolicy.switchNow(now - stalledAt + AckWatch.SILENT_MS, offline)) {
                mark("stall-switch")
                return switchLeg(l)
            }
        }
    }

    private inner class Hedge(l: Leg) {
        var ready: Lease? = null // under lock, writable only while this hedge owns the slot
        val job = scope.launch(start = CoroutineStart.LAZY) {
            mark("warm-lease")
            val lease = runCatching { leases.acquire() }.getOrNull() ?: return@launch
            val accepted = synchronized(lock) {
                if (leg !== l || l.hedge !== this@Hedge) false else { ready = lease; true }
            }
            // acquire() is blocking: cancellation may already have happened. Release here, not in a new job that
            // could be cancelled with the publisher before it starts.
            if (!accepted) runCatching { leases.release(lease) }
        }
    }

    private fun warmLease(l: Leg) {
        val hedge = synchronized(lock) {
            if (leg !== l || l.hedge != null || offline) return
            Hedge(l).also { l.hedge = it }
        }
        hedge.job.start()
    }

    /** Detach before cancellation. Once detached, a late acquisition cannot change its ready lease. */
    private fun takeWarmLease(l: Leg, why: String? = null): Lease? {
        val hedge = synchronized(lock) { l.hedge.also { l.hedge = null } } ?: return null
        val active = hedge.job.isActive
        hedge.job.cancel()
        if (active && why != null) mark("warm-cancel:$why")
        return hedge.ready
    }

    private fun dropWarmLease(l: Leg, why: String? = null) {
        val lease = takeWarmLease(l, why) ?: return
        scope.launch { runCatching { leases.release(lease) } }
    }

    /** The old leg has been silent past the switch point: dial on the warm lease (or a fresh one) and install. */
    private suspend fun switchLeg(l: Leg) {
        val ready = takeWarmLease(l)
        // Leg loss is the ordinary path from here: the machine redials (and uses no warm lease) if this fails.
        val lease = ready?.takeIf { leaseFresh(it) } ?: run { ready?.let { runCatching { leases.release(it) } }; null }
        if (lease == null) { lost(LegFailure.Network("no acknowledgements"), from = l); return }
        val moq = try { connect(lease.url, tls) } catch (e: Throwable) {
            runCatching { leases.release(lease) }; lost(LegFailure.Network("no acknowledgements"), from = l); return
        }
        if (synchronized(lock) { leg !== l }) { runCatching { moq.close() }; runCatching { leases.release(lease) }; return }
        install(lease, moq, l.video, l.audio, l.asc ?: if (l.audio) audioConfig() else null, replacing = l)
    }

    private fun leaseFresh(l: Lease) = nowMs() < l.requestStartedMs + l.expiresInMs - 2_000

    private object Backoff { fun ms(attempt: Int) = minOf(4_000L, 500L shl minOf(attempt, 3)) }

    private suspend fun watchClosed(l: Leg) {
        val failure = try { l.moq.session.closed(); null } catch (e: Throwable) { classifyMoq(e) }
        if (synchronized(lock) { leg !== l }) return
        // One status read decides why it ended (taken over, revoked, expired, refused) before any redial. It blocks and
        // cancelling this job does not end it, so another leg may be live when it answers.
        val ended = (leases as? EnginePublishLeases)?.let { runCatching { it.status(l.lease) }.getOrNull() }
        lost(ended?.endFailure() ?: failure ?: LegFailure.Network("closed"), from = l)
    }

    private suspend fun pollStatus(l: Leg) {
        val src = leases as? EnginePublishLeases ?: return
        var misses = 0
        while (synchronized(lock) { leg === l }) {
            val s = runCatching { src.status(l.lease) }.getOrNull()
            val rtt = runCatching { l.moq.session.stats().rttUs?.toLong()?.div(1000) }.getOrNull()
            // The read blocks: what it says counts only if [l] is still the live leg now that it has answered.
            val show = synchronized(lock) {
                if (leg !== l) return
                val rttChanged = rtt != null && (rttMs == null || kotlin.math.abs(rtt - rttMs!!) >= 5)
                if (rtt != null) rttMs = rtt
                val was = status
                if (s != null) {
                    misses = 0
                    status = s
                    rttChanged || s.receiving != was?.receiving || s.tally != was?.tally || s.video != was?.video || s.audio != was?.audio
                } else if (++misses == 3 && was?.receiving == true) {
                    status = was.copy(state = "unknown") // stop claiming "Sending" without the engine's word
                    true
                } else false
            }
            if (s?.receiving == true) reached("engine-receiving")
            s?.endFailure()?.let { if (it.hold != null) { lost(it, from = l); return } }
            if (show) view()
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
