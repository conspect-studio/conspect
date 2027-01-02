package studio.conspect.cast.tv.live.moq

import android.media.AudioAttributes
import android.os.SystemClock
import android.view.Surface
import dev.moq.Moq
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeout
import studio.conspect.cast.tv.live.media.AudioDecoder
import studio.conspect.cast.tv.live.media.AvcConfig
import studio.conspect.cast.tv.live.media.Coded
import studio.conspect.cast.tv.live.media.CodecFault
import studio.conspect.cast.tv.live.media.FeedGate
import studio.conspect.cast.tv.live.media.Faults
import studio.conspect.cast.tv.live.media.Nal
import studio.conspect.cast.tv.live.media.PlaybackClock
import studio.conspect.cast.tv.live.media.ReturnSurfaceLease
import studio.conspect.cast.tv.live.media.ReturnSurfaceSlot
import studio.conspect.cast.tv.live.media.VideoDecoder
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
import uniffi.moq.MoqAudio
import uniffi.moq.MoqMediaConsumer
import uniffi.moq.MoqVideo
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.Executor
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * Delivery budgets. With the defaults (maxAgeUs 0) every non-latest group is skipped at once, both by the relay cache
 * and by the local jitter buffer: audio groups are ~100 ms each, so any group that is not the newest when it arrives
 * is lost. In run 51786510274 and its successor the play leg got about 2/3 of the audio frames this way.
 *
 * Audio: 1 s. The transport must not decide what is too late to hear: a stall up to 1 s (the emulator showed 450-670
 * ms scheduling stalls) is delivered complete, and the decoder's live-edge policy (EdgeController: adaptive target, rate correction, cuts only for large errors; whole AAC
 * units, 5 ms fade) drops what is behind, counted in edge_dropped_units / trims_per_min. Past 1 s a stalled group is
 * skipped by the transport: that audio is too old to be worth decoding. Audio wins under contention (priority 2).
 * Video keeps 500 ms: a late picture is dropped by the renderer anyway and the next keyframe recovers.
 */
internal val AUDIO_SUBSCRIPTION = uniffi.moq.MoqSubscription(priority = 2u, maxAgeUs = 1_000_000uL)
internal val VIDEO_SUBSCRIPTION = uniffi.moq.MoqSubscription(priority = 1u, maxAgeUs = 500_000uL)

/**
 * Lease DELETEs outlive the player: its final teardown cancels the player's scope, and a leg can arrive after that.
 * Process-wide and bounded (2 daemon workers, 32 waiting); submitting never blocks. A DELETE refused by a full queue
 * is reported and dropped: that lease ends at its own expiry.
 */
private val leaseCleanup = ThreadPoolExecutor(2, 2, 10, TimeUnit.SECONDS, ArrayBlockingQueue<Runnable>(32),
    { task -> Thread(task, "return-lease-cleanup").apply { isDaemon = true } }).apply { allowCoreThreadTimeOut(true) }

/** One release per leg. Neither the queued task nor the release owner needs the player or its cancelled scope. */
internal class ReturnLeaseRelease(
    private val source: LeaseSource,
    private val lease: Lease,
    private val executor: Executor = leaseCleanup,
) {
    private val submitted = AtomicBoolean()
    fun close() {
        if (!submitted.compareAndSet(false, true)) return
        try {
            executor.execute { runCatching { source.release(lease) } }
        } catch (e: RejectedExecutionException) {
            Faults.report("return lease cleanup", e)
        }
    }
}

/**
 * Plays an engine output (the mix-minus return) over MoQ (#1070 slice 1): H.264 to a Surface and AAC to an
 * AudioTrack, audio-mastered A/V sync, stall detection, bounded redial with a fresh lease per dial, and
 * make-before-break lease renewal (8 s before expiry, as the web player). State goes to [onState] on the main
 * thread's caller-provided executor; nothing here touches UI.
 *
 * No failure ends it (owner decision): network drops redial for ever; auth, capacity and codec errors hold it in
 * [LegState.Held] until the owner calls [resume]. They are never retried over another transport here (the WebRTC fallback is the owner's decision on [LegFailure.Unavailable]).
 */
internal class MoqReturnPlayer(
    private val leases: LeaseSource,
    private val surface: Surface?,
    private val tls: MoqTls,
    private val onState: (LegState) -> Unit,
    private val stats: (PlayerStats) -> Unit = {},
    private val audioUsage: Int = AudioAttributes.USAGE_VOICE_COMMUNICATION,
    private val nowMs: () -> Long = SystemClock::elapsedRealtime,
    private val stallMs: Long = 3_000,
    /** Diagnostic progress (no URLs or tickets): lease, dialled, announced, catalog, decoder-configured,
     *  first-decoded, first-rendered, first-audio. Each name is reported once per player. */
    private val stage: (String) -> Unit = {},
    /** Every video codec fault with its details (diagnostics; the decoder has already rebuilt). */
    private val faults: (CodecFault) -> Unit = {},
    /** KEY_LOW_LATENCY on the video decoder (API 30+). A diagnostic switch for the probe; true in the app. */
    private val videoLowLatency: Boolean = true,
    /** Delivery budgets; a diagnostic switch for the probe (maxAge 0 for the before/after delay comparison). */
    private val audioSubscription: uniffi.moq.MoqSubscription = AUDIO_SUBSCRIPTION,
    private val videoSubscription: uniffi.moq.MoqSubscription = VIDEO_SUBSCRIPTION,
    private val surfaceSlot: ReturnSurfaceSlot<Surface>? = null,
    private val connect: suspend (String, MoqTls) -> Moq = { url, options -> dialMoq(url, options) },
) {
    private val stagesSeen = java.util.Collections.synchronizedSet(HashSet<String>())
    private fun reached(name: String) { if (stagesSeen.add(name)) stage(name) }

    data class PlayerStats(val transport: Transport, val videoRendered: Long, val videoDropped: Long,
        val renewals: Int, val reconnects: Int, val rttUs: Long?, val recvRateBps: Long?)

    /** Fault boundary: an unexpected throw in one job is logged and ends that job, never the process. */
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO +
        kotlinx.coroutines.CoroutineExceptionHandler { _, t -> studio.conspect.cast.tv.live.media.Faults.report("return", t) })
    private val machine = LegMachine(TransportPolicy(listOf(Transport.MOQ)))
    private val lock = Any()
    private val feeds = AtomicInteger(0)
    private var gate: FeedGate? = null
    private val clock = PlaybackClock(latencyUs = 150_000)
    private val clockLock = Any()
    @Volatile private var video: VideoDecoder? = null
    private val surfaceUpdates = Channel<ReturnSurfaceLease<Surface>?>(Channel.CONFLATED)
    private var surfaceObserver: AutoCloseable? = null
    private var desiredSurface: ReturnSurfaceLease<Surface>? = null
    private var surfaceTicket: ReturnSurfaceLease<Surface>.Ticket? = null
    private var videoRequest: Any? = null
    private var audioStarted = false
    private var audio: AudioDecoder? = null
    @Volatile private var lastMediaMs = 0L
    @Volatile private var flowing = false
    private var renewals = 0
    private var reconnects = 0
    private var current: Leg? = null
    private var pending: Leg? = null
    private var watchdog: Job? = null
    private val mediaFlowEpoch = studio.conspect.cast.tv.live.media.MediaFlowEpochGate()

    @Volatile var returnMuted = false
        set(v) { field = v; audio?.muted = v }
    @Volatile var returnVolume = 1f
        set(v) { field = v; audio?.volume = v }

    private inner class Leg(val id: Int, val lease: Lease, val moq: Moq) {
        val renewalEnded = CompletableDeferred<Unit>()
        var picture: Picture? = null
        var hasAudio = false
        val jobs = ArrayList<Job>()
        val consumers = ArrayList<MoqMediaConsumer>()
        private val release = ReturnLeaseRelease(leases, lease)
        fun close() {
            jobs.forEach { it.cancel() }
            consumers.forEach { runCatching { it.cancel() } }
            runCatching { moq.close() }
            release.close()
        }
    }

    private class Picture(val config: AvcConfig, val width: Int, val height: Int)

    /** Local counters (decoder side). Not evidence of anything the engine did. */
    val videoRendered: Long get() = video?.rendered ?: 0
    val videoDropped: Long get() = video?.dropped ?: 0
    val videoRebuilds: Long get() = video?.rebuilds ?: 0
    val videoCodecName: String? get() = video?.codecName
    val audioPlayedFrames: Long get() = audio?.playedFrames ?: 0
    val audioPeak: Int get() = audio?.lastPeak ?: 0
    val audioDecodedFrames: Long get() = audio?.decodedFrames ?: 0
    val audioDroppedFrames: Long get() = audio?.droppedFrames ?: 0
    /**
     * Return delay, measured on the device: for the newest audio unit, the media time minus the media time audible
     * at that moment (from the AudioTrack timestamp). The receive-to-ear part of the delay; the sender's network
     * part is added by the caller when it knows the sender clock. Null until audio plays.
     */
    /**
     * Where the audio delay sits, ms: received-but-not-decoded (newest received pts minus newest decoded pts, i.e. the
     * player's input queue plus the codec), decoded PCM waiting for the AudioTrack, and the AudioTrack itself.
     * Join backlog (the relay's groups delivered at subscribe) shows as [joinBurstMs].
     */
    fun audioStages(): String {
        val a = audio ?: return "none"
        val dec = if (a.lastOutPtsUs == Long.MIN_VALUE) -1 else (lastAudioPtsUs - a.lastOutPtsUs) / 1_000
        return "recv_to_decoded=$dec,pcm_pending=${a.pendingMs},track=${a.trackMs},track_level=${a.trackLevelMs},join_burst=$joinBurstMs," +
            "edge_dropped_units=${a.edgeDroppedUnits},edge_dropped_pcm_ms=${a.edgeDroppedPcmMs},trims_per_min=${a.trimsLastMinute()}"
    }
    /** Media span (ms) delivered within the first 200 ms after the first audio unit: the relay's backlog at join. */
    @Volatile var joinBurstMs = -1L
        private set
    @Volatile private var firstAudioAtNs = 0L
    @Volatile private var firstAudioPtsUs = 0L

    val audioTrimEvents: Long get() = audio?.trimEvents ?: 0
    val audioUnderruns: Int get() = audio?.underruns ?: 0
    /** Raw silence a listener hears (ms, gaps) and the audio thread's stalls; see SilenceMeter / StallCounter. */
    val audioSilentMs: Long get() = audio?.silence?.silentMs ?: 0
    val audioSilentGaps: Int get() = audio?.silence?.gaps ?: 0
    fun audioStalls(): String = audio?.stalls?.toString() ?: "none"
    val audioEdgeTargetMs: Long get() = audio?.edgeTargetMs ?: -1
    val audioTrackLevelMs: Long get() = audio?.trackLevelMs ?: -1
    val audioImplausibleAhead: Long get() = audio?.implausibleAhead ?: 0
    fun audioRateCounts(): String = audio?.rateCounts() ?: "none"
    fun audioEdgeEvents(): List<String> = audio?.edgeEvents().orEmpty()

    fun audioBufferedMs(): Long? {
        // The same end-to-end figure the live-edge bound acts on.
        return audio?.aheadMs(lastAudioPtsUs)
    }
    /** A/V offset: the video frame rendered last minus the audio audible at that moment, ms (positive = video ahead). */
    @Volatile var avOffsetMs: Long? = null
        private set
    /** Display reports that only echoed the requested release time (no independent display clock). */
    val echoed: Long get() = video?.echoed ?: 0
    @Volatile private var lastAudioPtsUs = 0L
    /** Audio access units: received from the relay, admitted by the gate, refused by a full decoder input. */
    @Volatile var audioUnitsIn = 0L
        private set
    @Volatile var audioUnitsAdmitted = 0L
        private set
    @Volatile var audioUnitsRefused = 0L
        private set
    val renewalCount: Int get() = renewals
    /** Renewal attempts (each lease + dial), renewals that ended without a matching overlap, total overlap ms. */
    @Volatile var renewalAttempts = 0
        private set
    @Volatile var renewalFailures = 0
        private set
    @Volatile var overlapMs = 0L
        private set
    @Volatile private var pendingSinceMs = 0L
    /** Sound switches spliced at a matching unit, and media time skipped by forced ones (ms). */
    val audioSplices: Int get() = synchronized(lock) { gate?.audioSplices ?: 0 } + splicesBefore
    private var splicesBefore = 0
    /** One line per renewal attempt and outcome (no URLs): the evidence a gap is explained by. */
    val renewalLog = java.util.concurrent.ConcurrentLinkedQueue<String>()
    /** Monotonic ms (System.nanoTime / 1e6, the DAC timestamp clock) of each leg switch (renewal promotion), for splitting splice gaps from stall gaps. */
    val switchTimes = java.util.concurrent.ConcurrentLinkedQueue<Long>()
    /** Silence gaps (end time, ms) as the listener heard them, newest last. */
    fun audioRecentGaps(): List<Pair<Long, Long>> = audio?.silence?.recentGaps().orEmpty()
    fun renewalReport(): String = "renewals=$renewals,attempts=$renewalAttempts,failures=$renewalFailures,overlap_ms=$overlapMs,splices=$audioSplices"

    /** The explicit local action that starts playback. */
    fun start() {
        synchronized(lock) {
            if (machine.state.terminal) return
            if (surfaceSlot != null && surfaceObserver == null) {
                surfaceObserver = surfaceSlot.observe { surfaceUpdates.trySend(it) }
                scope.launch { for (lease in surfaceUpdates) updateSurface(lease) }
            }
        }
        post(LegEvent.Start)
    }

    /** A held leg (auth, session ended, codec, takeover) was resolved by the owner: dial again. */
    fun resume() = post(LegEvent.Resume)

    val currentState: LegState get() = synchronized(lock) { machine.state }

    /** The default network changed: a leg waiting to redial goes at once. */
    fun networkChanged() = post(LegEvent.NetworkChanged(nowMs()))

    /** Final: user stop, background, lock. Releases every lease and codec. */
    fun stop() {
        post(LegEvent.Stop)
    }

    private fun post(e: LegEvent) {
        val (effects, state) = synchronized(lock) { machine.on(e) to machine.state }
        applyEffects(effects, state)
    }

    private fun applyEffects(effects: List<LegEffect>, state: LegState) {
        onState(state)
        for (fx in effects) when (fx) {
            is LegEffect.Dial -> scope.launch { dial(fx.attempt) }
            is LegEffect.ScheduleRetry -> scope.launch { delay(fx.delayMs); post(LegEvent.RetryDue(fx.attempt)) }
            LegEffect.Teardown -> teardown(final = state.terminal)
        }
    }

    private fun teardown(final: Boolean) {
        synchronized(lock) {
            mediaFlowEpoch.begin(-1L)
            watchdog?.cancel(); watchdog = null
            current?.close(); current = null
            pending?.close(); pending = null
            splicesBefore += gate?.audioSplices ?: 0
            gate = null
            flowing = false
            audioStarted = false
            if (surfaceSlot != null || final) dropVideoLocked() else video?.flush()
            // A failed codec cannot recover by flushing. Invalidate callbacks before asynchronous release.
            audioOwner = null
            audio?.release(); audio = null
            if (final) {
                desiredSurface = null
                surfaceObserver?.close(); surfaceObserver = null
                surfaceUpdates.cancel()
                scope.cancel()
            }
            synchronized(clockLock) { clock.reset() }
        }
    }

    private fun lost(f: LegFailure, from: Leg? = null): Boolean {
        val (effects, state) = synchronized(lock) {
            if (from != null && current !== from) return false
            if (machine.state is LegState.Live) reconnects++
            machine.on(LegEvent.Lost(f, nowMs())) to machine.state
        }
        applyEffects(effects, state)
        return true
    }

    private suspend fun dial(attempt: Int) {
        val leg = try { open() } catch (e: LeaseRefused) { lost(e.failure); return } catch (e: Throwable) { lost(classifyMoq(e)); return }
        val accepted = synchronized(lock) {
            if ((machine.state as? LegState.Connecting)?.attempt != attempt || current != null) false else {
                if (current == null) {
                    flowing = false
                    mediaFlowEpoch.begin(leg.id.toLong())
                }
                current = leg
                gate = FeedGate(hasVideo = leg.lease.videoTrack != null && surface != null,
                    hasAudio = leg.lease.audioTrack != null).also { it.begin(leg.id) }
                true
            }
        }
        if (!accepted) { leg.close(); return }
        try {
            subscribe(leg, initial = true)
        } catch (e: Throwable) {
            lost(classifyMoq(e), from = leg)
            return
        }
        synchronized(lock) {
            if (machine.state.terminal || current !== leg) return
            lastMediaMs = nowMs()
            watchdog = scope.launch { watch() }
            scheduleRenewal(leg)
        }
    }

    private suspend fun open(): Leg {
        val lease = leases.acquire()
        reached("lease")
        val moq = try { connect(lease.url, tls) } catch (e: Throwable) { runCatching { leases.release(lease) }; throw e }
        reached("dialled")
        return Leg(feeds.incrementAndGet(), lease, moq)
    }

    /** Keep the video subscription live even while no view can display it. */
    private suspend fun subscribe(leg: Leg, initial: Boolean) {
        val broadcast = withTimeout(10_000) { leg.moq.announcedBroadcast(leg.lease.broadcast).available() }
        reached("announced")
        val catalog = withTimeout(5_000) { broadcast.subscribeCatalog().next() } ?: throw IllegalStateException("no catalog")
        reached("catalog")
        val v: Pair<String, MoqVideo>? = leg.lease.videoTrack?.let { name -> catalog.video[name]?.let { name to it } }
            ?: catalog.video.entries.firstOrNull()?.toPair()
        val a: Pair<String, MoqAudio>? = (leg.lease.audioTrack?.let { name -> catalog.audio[name]?.let { name to it } }
            ?: catalog.audio.entries.firstOrNull { it.value.codec.startsWith("mp4a.40.") }?.toPair())
        if (v == null && a == null) throw IllegalStateException("catalog has no playable track")
        val picture = v?.second?.takeIf { surface != null || surfaceSlot != null }?.let {
            Picture(AvcConfig.parse(checkNotNull(it.description) { "video without avcC" }),
                it.coded?.width?.toInt() ?: 1280, it.coded?.height?.toInt() ?: 720)
        }
        synchronized(lock) {
            if (machine.state.terminal || (current !== leg && pending !== leg)) return
            leg.picture = picture
            leg.hasAudio = a != null
            if (initial) {
                if (picture != null && surface != null && video == null) installVideoLocked(surface, picture) {}
                gate?.setVideoExpected(video != null && picture != null)
                requestVideoLocked()
                createAudioLocked(a?.second)
            }
        }
        if (v != null && picture != null) {
            val c = broadcast.subscribeMedia(v.first, v.second.container, videoSubscription)
            startPump(leg, c, isVideo = true, prefix = picture.config.lengthSize)
        }
        if (a != null) {
            val c = broadcast.subscribeMedia(a.first, a.second.container, audioSubscription)
            startPump(leg, c, isVideo = false, prefix = 0)
        }
    }

    private fun startPump(leg: Leg, consumer: MoqMediaConsumer, isVideo: Boolean, prefix: Int) {
        synchronized(lock) {
            if (machine.state.terminal || (current !== leg && pending !== leg)) {
                runCatching { consumer.cancel() }
                return
            }
            leg.consumers += consumer
            leg.jobs += scope.launch { pump(leg, consumer, isVideo, prefix) }
        }
    }

    private fun updateSurface(lease: ReturnSurfaceLease<Surface>?) {
        val state = synchronized(lock) {
            if (machine.state.terminal || desiredSurface === lease) return
            desiredSurface = lease
            dropVideoLocked()
            requestVideoLocked()
            if (video == null && audioStarted) mediaFlowingLocked() else null
        }
        state?.let(onState)
    }

    private fun dropVideoLocked() {
        videoRequest = null
        surfaceTicket?.cancelWaiting(); surfaceTicket = null
        val old = video
        video = null
        avOffsetMs = null
        gate?.setVideoExpected(false)
        gate?.switched()?.let(::promotePendingLocked)
        old?.release()
    }

    private fun requestVideoLocked() {
        val lease = desiredSurface ?: return
        if (current?.picture == null || videoRequest != null || video != null || machine.state.terminal) return
        val request = Any()
        videoRequest = request
        surfaceTicket = lease.borrow { ticket ->
            val owned = synchronized(lock) {
                val picture = current?.picture
                if (machine.state.terminal || videoRequest !== request || picture == null) false else {
                    try {
                        installVideoLocked(lease.target, picture, ticket::giveBack)
                        gate?.setVideoExpected(true)
                        true
                    } catch (e: Exception) {
                        videoRequest = null
                        Faults.report("return surface", e)
                        false
                    }
                }
            }
            if (!owned) ticket.giveBack()
        }
        if (surfaceTicket == null) videoRequest = null
    }

    private fun installVideoLocked(target: Surface, picture: Picture, released: () -> Unit) {
        val listener = object : VideoDecoder.Listener {
            lateinit var decoder: VideoDecoder
            private fun ifCurrent(action: () -> Unit): Unit = synchronized(lock) {
                if (video === decoder && current != null && !machine.state.terminal) action()
            }

            override fun onConfigured() = ifCurrent { reached("decoder-configured") }
            override fun onFirstDecoded() = ifCurrent { reached("first-decoded") }
            override fun onFirstFrame() {
                val state = synchronized(lock) {
                    if (video !== decoder || machine.state.terminal) return
                    reached("first-rendered")
                    mediaFlowingLocked()
                }
                state?.let(onState)
            }
            override fun onRendered(ptsUs: Long) {}
            // A/V offset from two independent clocks only: the system's display time of a frame (not an echo of
            // the release time we asked for, filtered in VideoDecoder) against the AudioTrack's DAC timestamp.
            // No independent report: stays null and prints "unmeasured".
            override fun onDisplayed(ptsUs: Long, systemNs: Long) = ifCurrent {
                val a = audio ?: return@ifCurrent
                val played = a.lastPlayedMediaUs.takeIf { it != Long.MIN_VALUE } ?: return@ifCurrent
                val audibleThen = played + (systemNs - a.lastPlayedAtNs) / 1_000
                avOffsetMs = (ptsUs - audibleThen) / 1_000
            }
            // Video fell behind: resync the picture only; audio keeps playing.
            override fun onBacklog() = ifCurrent { gate?.resyncVideo(); decoder.flush(); Unit }
            // The decoder rebuilds itself; playback only resyncs at the next keyframe. Never a leg failure.
            override fun onFault(fault: CodecFault) = ifCurrent { faults(fault); gate?.resyncVideo() }
            override fun onError(e: Exception) {
                val state = synchronized(lock) {
                    if (video !== decoder || current == null || machine.state.terminal) return
                    if (surfaceSlot == null) {
                        val effects = machine.on(LegEvent.Lost(LegFailure.Codec("video decoder: ${e.javaClass.simpleName}"), nowMs()))
                        return@synchronized effects to machine.state
                    }
                    // An optional output failure must not stop the active audio/transport.
                    Faults.report("return surface", e)
                    dropVideoLocked()
                    if (audioStarted) mediaFlowingLocked()?.let { emptyList<LegEffect>() to it } else null
                }
                state?.let { (effects, next) -> applyEffects(effects, next) }
            }
        }
        val decoder = VideoDecoder(target, picture.config, picture.width, picture.height, clock, clockLock,
            listener, lowLatency = videoLowLatency, onReleased = released)
        listener.decoder = decoder
        video = decoder
        try {
            check(decoder.start()) { "video handler stopped" }
        } catch (e: Exception) {
            video = null
            decoder.release()
            throw e
        }
    }

    private var audioOwner: Any? = null

    private fun createAudioLocked(a: MoqAudio?) {
        if (a != null && audio == null) {
            val asc = checkNotNull(a.description) { "audio without AudioSpecificConfig" }
            val owner = Any()
            audioOwner = owner
            audio = AudioDecoder(asc, a.sampleRate.toInt(), a.channelCount.toInt(), clock, clockLock, audioUsage,
                object : AudioDecoder.Listener {
                    override fun onFirstAudio() {
                        val state = synchronized(lock) {
                            if (audioOwner !== owner || current == null || machine.state.terminal) return
                            reached("first-audio")
                            audioStarted = true
                            if (video == null) mediaFlowingLocked() else null
                        }
                        state?.let(onState)
                    }
                    override fun onError(e: Exception) {
                        synchronized(lock) {
                            if (audioOwner === owner) lost(LegFailure.Codec("audio decoder: ${e.javaClass.simpleName}"))
                        }
                    }
                })
            audio?.apply { muted = returnMuted; volume = returnVolume; start() }
        }
    }

    private fun mediaFlowingLocked(): LegState? {
        val active = current ?: return null
        if (machine.state !is LegState.Connecting || gate?.active != active.id || !mediaFlowEpoch.report(active.id.toLong())) return null
        flowing = true
        machine.on(LegEvent.Flowing(nowMs()))
        return machine.state
    }

    private suspend fun pump(leg: Leg, consumer: MoqMediaConsumer, isVideo: Boolean, prefix: Int) {
        try {
            while (true) {
                val f = consumer.next() ?: break
                if (f.payload.isEmpty()) continue // moq-mux closes each group with an empty frame
                val pts = f.timestampUs.toLong()
                if (!isVideo) {
                    audioUnitsIn++; lastAudioPtsUs = pts
                    val now = System.nanoTime()
                    if (firstAudioAtNs == 0L) { firstAudioAtNs = now; firstAudioPtsUs = pts }
                    else if (now - firstAudioAtNs <= 200_000_000L) joinBurstMs = (pts - firstAudioPtsUs) / 1_000
                }
                // Bind conversion and admission to the same decoder. A delta admitted by an old gate must not
                // become the first frame of a replacement decoder, and a malformed IDR must not open the gate.
                val decoder = if (isVideo) video else null
                val annexB = if (decoder != null) {
                    try { Nal.avccToAnnexB(f.payload, prefix) } catch (_: IllegalArgumentException) { continue }
                } else null
                synchronized(lock) {
                    val g = gate ?: return
                    if (machine.state.terminal || (current !== leg && pending !== leg)) return
                    // Sound and picture switch feeds separately, each at its own matching point (FeedGate).
                    if (isVideo) {
                        if (decoder != null && decoder === video && annexB != null && g.admitVideo(leg.id, pts, f.keyframe)) {
                            lastMediaMs = nowMs()
                            decoder.push(Coded(annexB, pts, f.keyframe))
                        } else if (video == null && current === leg && !leg.hasAudio) {
                            // A headless video-only subscription still has incoming media.
                            lastMediaMs = nowMs()
                        }
                    } else {
                        val sound = g.audio(leg.id, pts, Coded(f.payload, pts, false))
                        if (sound.isNotEmpty()) lastMediaMs = nowMs()
                        // A held run and the unit that released it never interleave with the other leg's thread.
                        for (u in sound) { audioUnitsAdmitted++; if (audio?.push(u as Coded) == false) audioUnitsRefused++ }
                    }
                    g.switched()?.let(::promotePendingLocked)
                }
            }
        } catch (e: Throwable) {
            if (e is kotlinx.coroutines.CancellationException) return
            trackEnded(leg, classifyMoq(e))
            return
        }
        trackEnded(leg, LegFailure.Network("track ended"))
    }

    /** Only the first failure of a pending leg clears it and wakes the current leg's renewal worker. */
    private fun dropPendingLocked(leg: Leg): Boolean {
        if (pending !== leg) return false
        pending = null
        gate?.dropPending(leg.id)
        leg.close()
        leg.renewalEnded.complete(Unit)
        return true
    }

    private fun trackEnded(leg: Leg, failure: LegFailure) {
        synchronized(lock) {
            if (dropPendingLocked(leg) || current !== leg) return
            // If the current leg ends first, hand over at once instead of dropping both legs.
            val g = gate
            if (pending != null && g != null) {
                val before = g.renewalGapUs
                for (u in g.forceSwitch()) { audioUnitsAdmitted++; if (audio?.push(u as Coded) == false) audioUnitsRefused++ }
                renewalFailures++
                renewalLog += "forced t=${nowMs()} gap_ms=${(g.renewalGapUs - before) / 1000}"
                g.switched()?.let { promotePendingLocked(it, forced = true) }
                return
            }
        }
        lost(failure, from = leg)
    }

    private fun promotePendingLocked(retiredId: Int, forced: Boolean = false) {
        val old = current?.takeIf { it.id == retiredId } ?: return
        val next = pending?.takeIf { it.id == gate?.active } ?: return
        current = next
        pending = null
        // The replacement may still be subscribing. Give it one stall window from the handover.
        if (forced) lastMediaMs = nowMs()
        if (machine.state is LegState.Connecting) mediaFlowEpoch.begin(next.id.toLong())
        old.close()
        renewals++
        switchTimes += System.nanoTime() / 1_000_000
        overlapMs += (nowMs() - pendingSinceMs).coerceAtLeast(0)
        scheduleRenewal(next)
    }

    /**
     * Make-before-break renewal (connect contract, "Playback renewal"): from half the lease's life, open the next
     * lease, dial, subscribe; FeedGate switches sound and picture at matching points and [promotePendingLocked] closes the
     * old leg. Retries with short backoff until the old lease's stop point. Both legs receive during the overlap only
     * (the old one is closed as soon as both tracks switched), so a weak uplink carries double for about a GOP.
     * If nothing replaced it by the stop point, the leg is dropped and redialled normally: one gap, logged as a
     * renewal failure.
     */
    /** Caller holds the player lock while registering the renewal job. */
    private fun scheduleRenewal(leg: Leg) {
        val t = leg.lease.timer
        if (machine.state.terminal || current !== leg) return
        leg.jobs += scope.launch {
            delay((t.renewAtMs - nowMs()).coerceAtLeast(0))
            var attempt = 0
            while (t.canRenew(nowMs()) && synchronized(lock) { current === leg && pending == null }) {
                attempt++; renewalAttempts++
                val next = try { open() } catch (e: LeaseRefused) {
                    if (e.failure.hold != null) { lost(e.failure, from = leg); return@launch }
                    null
                } catch (_: Throwable) { null }
                if (next != null) {
                    val ok = synchronized(lock) {
                        if (current !== leg) false else {
                            pending = next
                            pendingSinceMs = nowMs()
                            gate?.offer(next.id)
                            // Forced promotion can close the old leg while the new one is still subscribing.
                            next.jobs += scope.launch {
                                try {
                                    subscribe(next, initial = false)
                                } catch (e: Throwable) {
                                    trackEnded(next, classifyMoq(e))
                                }
                            }
                            true
                        }
                    }
                    if (!ok) { next.close(); return@launch }
                    // Promotion cancels this worker, not the new subscription. A pending exit wakes this worker;
                    // only this worker applies backoff and retries.
                    if (synchronized(lock) { pending === next }) renewalLog += "attempt=$attempt waiting t=${nowMs()}"
                    next.renewalEnded.await()
                }
                renewalLog += "attempt=$attempt failed t=${nowMs()}"
                val retry = t.retryRenewAt(nowMs(), t.backoffMs(attempt)) ?: break
                delay((retry - nowMs()).coerceAtLeast(0))
            }
            // No replacement in time: stop this lease at its stop point, then redial normally.
            delay((t.stopAtMs - nowMs()).coerceAtLeast(0))
            if (synchronized(lock) { current?.id == leg.id && pending == null }) {
                renewalFailures++; renewalLog += "failed t=${nowMs()}"
                lost(LegFailure.Network("lease renewal failed"), from = leg)
            }
        }
    }

    private suspend fun watch() {
        while (true) {
            delay(500)
            val leg = synchronized(lock) { current } ?: return
            val idle = nowMs() - lastMediaMs
            if (idle > stallMs) {
                if (lost(LegFailure.Stalled, from = leg)) return
                continue // Promotion raced the timeout; keep watching the replacement.
            }
            val s = runCatching { leg.moq.session.stats() }.getOrNull()
            stats(PlayerStats(Transport.MOQ, videoRendered, videoDropped, renewals, reconnects, s?.rttUs?.toLong(), s?.estimatedRecvRateBps?.toLong()))
        }
    }
}
