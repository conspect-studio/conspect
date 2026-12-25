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
import uniffi.moq.MoqAudioFormat
import uniffi.moq.MoqAudioInit
import uniffi.moq.MoqBroadcastProducer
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
)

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
    private val videoHint: Pair<Int, Int>?,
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

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val machine = LegMachine(TransportPolicy(listOf(Transport.MOQ)))
    private val lock = Any()
    private var leg: Leg? = null
    @Volatile private var videoOut: MoqMediaProducer? = null
    @Volatile private var audioOut: MoqMediaProducer? = null
    @Volatile private var status: IngestStatus? = null
    @Volatile private var lastQuality: QualityDecision? = quality?.initial()
    private var audioSinceCut = 0
    /** A new leg sends nothing on video before an IDR (with SPS/PPS), so the engine never waits for the next one. */
    @Volatile private var awaitingKey = true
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
    /** Written into a connection that was not acknowledging at the time (lead: "sent, not confirmed"). */
    @Volatile var unconfirmedVideo = 0L
        private set
    @Volatile var unconfirmedAudio = 0L
        private set
    @Volatile private var peerSilent = false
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
        fun close() {
            jobs.forEach { it.cancel() }
            runCatching { broadcast.finish() }
            runCatching { moq.close() }
            scope.launch { runCatching { leases.release(lease) } }
        }
    }

    fun start() = post(LegEvent.Start)

    /** A held leg (auth, session ended, codec, takeover) was resolved by the owner: dial again. */
    fun resume() = post(LegEvent.Resume)

    /** The default network changed: a leg waiting to redial goes at once. */
    fun networkChanged() { mark("network"); post(LegEvent.NetworkChanged(nowMs())) }

    /**
     * Android reports no default network (lead, #1070): the live leg is down NOW, so the screen says Reconnecting
     * instead of "Sending" while units go into a dead connection. The redial waits for [networkChanged].
     */
    fun networkLost() {
        if (synchronized(lock) { leg == null }) return
        mark("network-lost")
        lost(LegFailure.Network("network lost"))
    }

    /** Final. Called on user Stop, lock, background, permission loss. Never resumes. */
    fun stop() = post(LegEvent.Stop)

    /** Encoder thread. Never blocks: no producer = dropped. */
    fun video(u: EncodedUnit) {
        val p = videoOut ?: run { droppedOffline++; return }
        if (awaitingKey) {
            if (!u.key) { droppedBeforeKey++; return }
            awaitingKey = false
            legsStartingOnKey++
            mark("first-key")
        }
        try {
            p.writeFrame(MoqFrame(u.payload, u.ptsUs.toULong()))
            if (peerSilent) pendingV++ else sentVideo++
            reached("first-video")
        } catch (e: Throwable) { droppedWrite++; fail(e) }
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
        onView(PublishView(s, s is LegState.Live && st?.receiving == true, st?.video == true, st?.audio == true,
            st?.tally ?: "unknown", lastQuality, rttMs))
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
                mark("retry:${fx.delayMs}"); delay(fx.delayMs); post(LegEvent.RetryDue(fx.attempt)) }
            LegEffect.Teardown -> teardown()
        }
        if (terminal) scope.launch { delay(2_000); scope.cancel() }
    }

    private fun teardown() {
        settlePending(confirmed = false)
        val old = synchronized(lock) { leg.also { leg = null } }
        videoOut = null; audioOut = null
        status = null
        old?.close()
    }

    private fun lost(f: LegFailure) = post(LegEvent.Lost(f, nowMs()))

    private suspend fun dial() {
        mark("dial")
        val asc = if (wantAudio) waitFor(5_000) { audioConfig() } else null
        if (wantAudio && asc == null) return lost(LegFailure.Codec("audio encoder produced no config"))
        if (asc != null) reached("audio-config")
        val lease = try { leases.acquire() } catch (e: LeaseRefused) { return lost(e.failure) }
            catch (e: Throwable) { return lost(LegFailure.Network(e.javaClass.simpleName)) }
        reached("lease"); mark("lease")
        val grant = (leases as? EnginePublishLeases)?.lastGrant
        val video = wantVideo && (grant?.camera ?: true)
        val audio = wantAudio && (grant?.mic ?: true)
        if (!video && !audio) { runCatching { leases.release(lease) }; return lost(LegFailure.SessionAuth(403)) } // grant allows neither track: the supervisor gets a new grant
        val moq = try { dialMoq(lease.url, tls) } catch (e: Throwable) {
            runCatching { leases.release(lease) }; return lost(classifyMoq(e))
        }
        try {
            reached("dialled"); mark("dialled")
            val broadcast = moq.createBroadcast(lease.broadcast)
            reached("broadcast")
            val v = if (video) broadcast.publishVideo(MoqVideoInit(MoqVideoFormat.AVC3, ByteArray(0),
                hint = videoHint?.let { (w, h) -> MoqVideoHint(coded = MoqDimensions(w.toUInt(), h.toUInt())) })) else null
            // Publisher max age (TRACK_INFO "Publisher Max Age", the ceiling on any subscriber's max_age): moq-ffi
            // 0.4.27 publishVideo/publishAudio accept the track with hang's container track_info, max_age = 30 s
            // (hang 0.21.24 container::MAX_AGE; moq-net's own default is 5 s), and the Init structs expose no field to
            // change it. 30 s is above anything the engine asks for (up to ~1.5 s), so the app leaves it.
            val a = if (audio) broadcast.publishAudio(MoqAudioInit(MoqAudioFormat.AAC, checkNotNull(asc))) else null
            reached("tracks")
            broadcast.announce(MoqRoute())
            reached("announced"); mark("announced")
            val l = Leg(lease, moq, broadcast)
            val accepted = synchronized(lock) {
                if (machine.state !is LegState.Connecting || leg != null) false else { leg = l; true }
            }
            if (!accepted) { l.close(); return }
            audioSinceCut = 0
            awaitingKey = true
            videoOut = v; audioOut = a
            requestKeyframe() // every new session starts at an IDR with SPS/PPS
            post(LegEvent.Flowing(nowMs())) // transport up; "Sending" still waits for the engine's own status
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

    /**
     * A dead path with the network still reported up (lead, #1070): QUIC keeps "sending" into it. Every 250 ms the
     * connection's received-packet count is read; while we send and nothing at all comes back (no ACK, nothing) for
     * [AckWatch.SILENT_MS], the leg is lost and redialled, so "Sending" ends within 2 s.
     */
    private suspend fun watchAcks(l: Leg) {
        val w = AckWatch()
        while (synchronized(lock) { leg === l }) {
            delay(250)
            val st = runCatching { l.moq.session.stats() }.getOrNull() ?: continue
            when (w.sample(st.packetsSent?.toLong(), st.packetsReceived?.toLong(), nowMs())) {
                AckWatch.Verdict.OK -> if (peerSilent) settlePending(confirmed = true)
                AckWatch.Verdict.SILENT -> peerSilent = true
                AckWatch.Verdict.DEAD -> { mark("ack-silent"); lost(LegFailure.Network("no acknowledgements")); return }
            }
        }
    }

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

    companion object { const val AUDIO_FRAMES_PER_GROUP = 5 } // 5 x 1024 / 48 kHz = 107 ms
}

/**
 * Peer liveness from QUIC counters, pure. OK: the peer sent something (an ACK at least) since the last sample, or we
 * sent nothing. SILENT: we sent and nothing came back since [silentSinceMs] (over 300 ms: a normal ACK delay is
 * 25 ms plus the round trip). DEAD: silent for [SILENT_MS] while sending.
 */
internal class AckWatch {
    enum class Verdict { OK, SILENT, DEAD }
    private var sent = -1L
    private var received = -1L
    private var silentSinceMs = -1L

    fun sample(packetsSent: Long?, packetsReceived: Long?, nowMs: Long): Verdict {
        if (packetsSent == null || packetsReceived == null) return Verdict.OK
        val sentMore = sent >= 0 && packetsSent > sent
        val heard = received >= 0 && packetsReceived > received
        sent = packetsSent; received = packetsReceived
        if (heard || !sentMore) { if (heard) silentSinceMs = -1; return Verdict.OK }
        if (silentSinceMs < 0) silentSinceMs = nowMs
        val silent = nowMs - silentSinceMs
        return when {
            silent >= SILENT_MS -> Verdict.DEAD
            silent >= 300 -> Verdict.SILENT
            else -> Verdict.OK
        }
    }

    /** 1.5 s of total silence while sending (an ACK is due every couple of packets), plus at most one 250 ms
     * sampling step and the ~200 ms since the last ACK: the leg is down within the 2 s lead asked for. */
    companion object { const val SILENT_MS = 1_500L }
}
