package studio.conspect.cast.tv.live.moq

import android.media.AudioAttributes
import android.os.SystemClock
import android.view.Surface
import dev.moq.Moq
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeout
import studio.conspect.cast.tv.live.media.AudioDecoder
import studio.conspect.cast.tv.live.media.AvcConfig
import studio.conspect.cast.tv.live.media.Coded
import studio.conspect.cast.tv.live.media.CodecFault
import studio.conspect.cast.tv.live.media.FeedGate
import studio.conspect.cast.tv.live.media.Nal
import studio.conspect.cast.tv.live.media.PlaybackClock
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
    surface: Surface?,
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
    picture: (() -> Surface?)? = null,
    /** Delivery budgets; a diagnostic switch for the probe (maxAge 0 for the before/after delay comparison). */
    private val audioSubscription: uniffi.moq.MoqSubscription = AUDIO_SUBSCRIPTION,
    private val videoSubscription: uniffi.moq.MoqSubscription = VIDEO_SUBSCRIPTION,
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
    private val optionalPicture = picture != null
    private val generation = PictureGeneration()
    private val target = picture ?: { surface }
    private val wantsPicture = picture != null || surface != null
    private val pictureLock = Any()
    @Volatile private var boundSurface: Surface? = null
    private var pictureClosed = false
    @Volatile private var video: VideoDecoder? = null
    @Volatile private var audio: AudioDecoder? = null
    // Full redials have a new decode timeline; overlap renewals keep it.
    @Volatile private var playbackEpoch = 0L
    @Volatile private var lastMediaMs = 0L
    @Volatile private var flowing = false
    private var renewals = 0
    private var reconnects = 0
    private var current: Leg? = null
    private var pending: Leg? = null
    private var watchdog: Job? = null

    @Volatile var returnMuted = false
        set(v) { field = v; audio?.muted = v }
    @Volatile var returnVolume = 1f
        set(v) { field = v; audio?.volume = v }

    private inner class Leg(val id: Int, val lease: Lease, val moq: Moq) {
        val jobs = ArrayList<Job>()
        val consumers = ArrayList<MoqMediaConsumer>()
        fun close() {
            jobs.forEach { it.cancel() }
            consumers.forEach { runCatching { it.cancel() } }
            runCatching { moq.close() }
            scope.launch { runCatching { leases.release(lease) } }
        }
    }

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
    fun start() = post(LegEvent.Start)

    /** A held leg (auth, session ended, codec, takeover) was resolved by the owner: dial again. */
    fun resume() = post(LegEvent.Resume)

    /** The default network changed: a leg waiting to redial goes at once. */
    fun networkChanged() = post(LegEvent.NetworkChanged(nowMs()))

    /** Final: user stop, background, lock. Releases every lease and codec. */
    fun stop() {
        post(LegEvent.Stop)
    }

    private fun post(e: LegEvent) {
        val (effects, state) = synchronized(lock) { machine.on(e) to machine.state }
        // The owner may immediately resume a held leg. Finish its teardown before telling the owner.
        if (LegEffect.Teardown in effects) teardown(final = state.terminal)
        synchronized(lock) { if (machine.state === state) onState(state) }
        for (fx in effects) when (fx) {
            is LegEffect.Dial -> scope.launch { dial(fx.attempt) }
            is LegEffect.ScheduleRetry -> scope.launch { delay(fx.delayMs); post(LegEvent.RetryDue(fx.attempt)) }
            LegEffect.Teardown -> Unit
        }
    }

    private fun teardown(final: Boolean) {
        synchronized(lock) {
            playbackEpoch++
            watchdog?.cancel(); watchdog = null
            current?.close(); current = null
            pending?.close(); pending = null
            splicesBefore += gate?.audioSplices ?: 0
            gate = null
            flowing = false
        }
        synchronized(pictureLock) {
            generation.retire()
            video?.release(); video = null; boundSurface = null
            if (final) pictureClosed = true
        }
        audio?.flush()
        synchronized(clockLock) { clock.reset() }
        if (final) {
            audio?.release(); audio = null
            scope.cancel()
        }
    }

    private fun lost(f: LegFailure) {
        if (synchronized(lock) { machine.state is LegState.Live }) reconnects++
        post(LegEvent.Lost(f, nowMs()))
    }

    private suspend fun dial(attempt: Int) {
        val leg = try { open() } catch (e: LeaseRefused) { return lost(e.failure) } catch (e: Throwable) { return lost(classifyMoq(e)) }
        val accepted = synchronized(lock) {
            if (machine.state !is LegState.Connecting || current != null) false else {
                current = leg
                gate = FeedGate(hasVideo = leg.lease.videoTrack != null && wantsPicture && !optionalPicture,
                    hasAudio = leg.lease.audioTrack != null).also { it.begin(leg.id); if (optionalPicture) it.resyncVideo() }
                true
            }
        }
        if (!accepted) { leg.close(); return }
        try {
            subscribe(leg, initial = true)
        } catch (e: Throwable) {
            return lost(classifyMoq(e))
        }
        lastMediaMs = nowMs()
        watchdog = scope.launch { watch() }
        scheduleRenewal(leg)
    }

    private suspend fun open(): Leg {
        val lease = leases.acquire()
        reached("lease")
        val moq = try { dialMoq(lease.url, tls) } catch (e: Throwable) { runCatching { leases.release(lease) }; throw e }
        reached("dialled")
        return Leg(feeds.incrementAndGet(), lease, moq)
    }

    /** Subscribe catalog + tracks of [leg]; create the decoders on the first leg only. */
    private suspend fun subscribe(leg: Leg, initial: Boolean) {
        val broadcast = withTimeout(10_000) { leg.moq.announcedBroadcast(leg.lease.broadcast).available() }
        reached("announced")
        val catalog = withTimeout(5_000) { broadcast.subscribeCatalog().next() } ?: throw IllegalStateException("no catalog")
        reached("catalog")
        val v: Pair<String, MoqVideo>? = leg.lease.videoTrack?.let { name -> catalog.video[name]?.let { name to it } }
            ?: catalog.video.entries.firstOrNull()?.toPair()
        val a: Pair<String, MoqAudio>? = (leg.lease.audioTrack?.let { name -> catalog.audio[name]?.let { name to it } }
            ?: catalog.audio.entries.firstOrNull { it.value.codec.startsWith("mp4a.40.") }?.toPair())
        if ((v == null || !wantsPicture) && a == null) throw IllegalStateException("catalog has no playable track")
        if (!optionalPicture && wantsPicture && leg.lease.videoTrack != null && v == null) error("missing required video")
        if (initial) synchronized(lock) {
            if (current !== leg) return
            createDecoders(a?.second, v != null && wantsPicture)
        }
        subscribeReturnTracks(optionalPicture && a != null, sound = {
            if (a != null) {
                val c = broadcast.subscribeMedia(a.first, a.second.container, audioSubscription)
                leg.consumers += c
                leg.jobs += scope.launch { pump(leg, c, isVideo = false, prefix = 0) }
            }
        }, picture = {
            if (v != null && wantsPicture) {
                val avcc = AvcConfig.parse(checkNotNull(v.second.description) { "video without avcC" })
                val c = broadcast.subscribeMedia(v.first, v.second.container, videoSubscription)
                leg.consumers += c
                leg.jobs += scope.launch { pump(leg, c, isVideo = true, prefix = avcc.lengthSize, track = v.second,
                    bestEffort = optionalPicture && a != null) }
            }
        })
    }

    /** The screen can disappear while the video track is stalled. No new frame is needed to free its codec. */
    fun detachPicture(old: Surface) {
        scope.launch {
            synchronized(pictureLock) {
                if (shouldDetachPicture(boundSurface, old)) retirePicture()
            }
        }
    }

    private fun retirePicture() {
        generation.retire()
        boundSurface = null
        val previous = video
        video = null
        previous?.release()
    }

    // Sample the current view on the media thread, never on the UI thread. The audio and lease stay live.
    private fun pictureFrame(v: MoqVideo, frame: Coded, epoch: Long) = synchronized(pictureLock) {
        if (pictureClosed || epoch != playbackEpoch) return@synchronized
        val surface = target()?.takeIf { it.isValid }
        if (surface !== boundSurface) retirePicture()
        if (surface == null || !pictureReady(boundSurface, surface, frame.key)) return@synchronized
        if (video == null) {
            boundSurface = surface
            val owner = generation.attach()
            val cfg = AvcConfig.parse(checkNotNull(v.description))
            val w = v.coded?.width?.toInt() ?: 1280
            val h = v.coded?.height?.toInt() ?: 720
            video = VideoDecoder(surface, cfg, w, h, clock, clockLock, object : VideoDecoder.Listener {
                private fun active(action: () -> Unit) = synchronized(pictureLock) {
                    if (epoch == playbackEpoch && generation.current(owner) && target() === surface && surface.isValid) action()
                }
                override fun onConfigured() = active { reached("decoder-configured") }
                override fun onFirstDecoded() = active { reached("first-decoded") }
                override fun onFirstFrame() = active { reached("first-rendered"); mediaFlowing(epoch) }
                override fun onRendered(ptsUs: Long) {}
                // A/V offset from two independent clocks only: the system's display time of a frame (not an echo of
                // the release time we asked for, filtered in VideoDecoder) against the AudioTrack's DAC timestamp.
                // No independent report: stays null and prints "unmeasured".
                override fun onDisplayed(ptsUs: Long, systemNs: Long) = active {
                    val a = audio ?: return@active
                    val played = a.lastPlayedMediaUs.takeIf { it != Long.MIN_VALUE } ?: return@active
                    val audibleThen = played + (systemNs - a.lastPlayedAtNs) / 1_000
                    avOffsetMs = (ptsUs - audibleThen) / 1_000
                }
                // Video fell behind: resync the picture only; audio keeps playing.
                override fun onBacklog() = active { resyncGateOnly(); video?.flush() }
                // The decoder rebuilds itself; playback only resyncs at the next keyframe. Never a leg failure.
                override fun onFault(fault: CodecFault) = active { faults(fault); resyncGateOnly() }
                override fun onError(e: Exception) = active {
                    lost(LegFailure.Codec("video decoder: ${e.javaClass.simpleName}"))
                }
            }, lowLatency = videoLowLatency).also { it.start() }
        }
        video?.push(frame)
    }

    private fun createDecoders(a: MoqAudio?, expectsPicture: Boolean) {
        if (a != null && audio == null) {
            val asc = checkNotNull(a.description) { "audio without AudioSpecificConfig" }
            audio = AudioDecoder(asc, a.sampleRate.toInt(), a.channelCount.toInt(), clock, clockLock, audioUsage,
                object : AudioDecoder.Listener {
                    override fun onFirstAudio() { reached("first-audio"); if (audioEstablishesLive(optionalPicture, expectsPicture)) mediaFlowing(playbackEpoch) }
                    override fun onError(e: Exception) = lost(LegFailure.Codec("audio decoder: ${e.javaClass.simpleName}"))
                }).also { it.muted = returnMuted; it.volume = returnVolume; it.start() }
        }
    }

    private fun mediaFlowing(epoch: Long) {
        synchronized(lock) {
            if (flowing || epoch != playbackEpoch || current == null || machine.state !is LegState.Connecting) return
            flowing = true
            machine.on(LegEvent.Flowing(nowMs()))
            onState(machine.state)
        }
    }

    /** A rebuilt video decoder: the picture waits for the next keyframe, the sound and its clock go on. */
    private fun resyncGateOnly() {
        synchronized(lock) { gate?.resyncVideo() }
    }

    private suspend fun pump(leg: Leg, consumer: MoqMediaConsumer, isVideo: Boolean, prefix: Int, track: MoqVideo? = null,
        bestEffort: Boolean = false) {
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
                var admitted = false
                var sound: List<Any?> = emptyList()
                val retired: Int?
                val epoch: Long
                synchronized(lock) {
                    val g = gate ?: return
                    epoch = playbackEpoch
                    // Sound and picture switch feeds separately, each at its own matching point (FeedGate).
                    if (isVideo) admitted = g.admitVideo(leg.id, pts, f.keyframe)
                    else sound = g.audio(leg.id, pts, Coded(f.payload, pts, false))
                    retired = g.switched()
                    // Fed in order under the lock: a held run and the unit that released it never interleave
                    // with the other leg's thread.
                    for (u in sound) { audioUnitsAdmitted++; if (audio?.push(u as Coded) == false) audioUnitsRefused++ }
                }
                if (retired != null) promotePending(retired)
                if (sound.isNotEmpty()) { lastMediaMs = nowMs(); continue }
                if (!admitted) continue
                lastMediaMs = nowMs()
                val annexB = try { Nal.avccToAnnexB(f.payload, prefix) } catch (_: IllegalArgumentException) { continue }
                pictureFrame(checkNotNull(track), Coded(annexB, pts, f.keyframe), epoch)
            }
            // Track ended. With a renewal leg ready this is the old lease running out: switch to it now (counted as a
            // renewal failure if the two never overlapped). Otherwise, for the active leg, a drop.
            if (bestEffort || oldLegEnded(leg)) return
            if (synchronized(lock) { current?.id == leg.id }) lost(LegFailure.Network("track ended"))
        } catch (e: Throwable) {
            if (bestEffort || e is kotlinx.coroutines.CancellationException) return
            if (oldLegEnded(leg)) return
            val isCurrent = synchronized(lock) { current?.id == leg.id }
            if (isCurrent) lost(classifyMoq(e)) else synchronized(lock) {
                if (pending?.id == leg.id) { gate?.dropPending(leg.id); pending?.close(); pending = null }
            }
        }
    }

    /** The current leg's media ended while a renewal leg is subscribed: hand over at once instead of dropping. */
    private fun oldLegEnded(leg: Leg): Boolean {
        val retired: Int?
        synchronized(lock) {
            if (current?.id != leg.id || pending == null) return false
            val g = gate ?: return false
            val before = g.renewalGapUs
            for (u in g.forceSwitch()) { audioUnitsAdmitted++; if (audio?.push(u as Coded) == false) audioUnitsRefused++ }
            renewalFailures++
            renewalLog += "forced t=${nowMs()} gap_ms=${(g.renewalGapUs - before) / 1000}"
            retired = g.switched()
        }
        if (retired != null) promotePending(retired)
        return true
    }

    private fun promotePending(retiredId: Int) {
        val old: Leg?
        synchronized(lock) {
            old = current?.takeIf { it.id == retiredId }
            val next = pending ?: return
            current = next
            pending = null
        }
        old?.close()
        renewals++
        switchTimes += System.nanoTime() / 1_000_000
        overlapMs += (nowMs() - pendingSinceMs).coerceAtLeast(0)
        current?.let { scheduleRenewal(it) }
    }

    /**
     * Make-before-break renewal (connect contract, "Playback renewal"): from half the lease's life, open the next
     * lease, dial, subscribe; FeedGate switches sound and picture at matching points and [promotePending] closes the
     * old leg. Retries with short backoff until the old lease's stop point. Both legs receive during the overlap only
     * (the old one is closed as soon as both tracks switched), so a weak uplink carries double for about a GOP.
     * If nothing replaced it by the stop point, the leg is dropped and redialled normally: one gap, logged as a
     * renewal failure.
     */
    private fun scheduleRenewal(leg: Leg) {
        val t = leg.lease.timer
        leg.jobs += scope.launch {
            delay((t.renewAtMs - nowMs()).coerceAtLeast(0))
            var attempt = 0
            while (synchronized(lock) { current?.id == leg.id && pending == null }) {
                attempt++; renewalAttempts++
                val next = try { open() } catch (e: LeaseRefused) {
                    if (e.failure.hold != null) { lost(e.failure); return@launch }
                    null
                } catch (_: Throwable) { null }
                if (next != null) {
                    val ok = synchronized(lock) {
                        if (current?.id != leg.id) false else { pending = next; pendingSinceMs = nowMs(); gate?.offer(next.id); true }
                    }
                    if (!ok) { next.close(); return@launch }
                    try { subscribe(next, initial = false); renewalLog += "attempt=$attempt ok t=${nowMs()}"; return@launch } catch (_: Throwable) {
                        synchronized(lock) { gate?.dropPending(next.id); if (pending?.id == next.id) pending = null }
                        next.close()
                    }
                }
                renewalLog += "attempt=$attempt failed t=${nowMs()}"
                val retry = t.retryRenewAt(nowMs(), t.backoffMs(attempt)) ?: break
                delay((retry - nowMs()).coerceAtLeast(0))
            }
            // No replacement in time: stop this lease at its stop point, then redial normally.
            delay((t.stopAtMs - nowMs()).coerceAtLeast(0))
            if (synchronized(lock) { current?.id == leg.id && pending == null }) {
                renewalFailures++; renewalLog += "failed t=${nowMs()}"
                lost(LegFailure.Network("lease renewal failed"))
            }
        }
    }

    private suspend fun watch() {
        while (true) {
            delay(500)
            val leg = synchronized(lock) { current } ?: return
            val idle = nowMs() - lastMediaMs
            if (idle > stallMs) { lost(LegFailure.Stalled); return }
            val s = runCatching { leg.moq.session.stats() }.getOrNull()
            stats(PlayerStats(Transport.MOQ, videoRendered, videoDropped, renewals, reconnects, s?.rttUs?.toLong(), s?.estimatedRecvRateBps?.toLong()))
        }
    }
}

/** A replacement display cannot consume dependent frames from the previous decoder. */
internal fun pictureReady(bound: Any?, target: Any?, key: Boolean): Boolean =
    target != null && (bound === target || key)

internal class PictureGeneration {
    private var owner: Any? = null
    fun attach(): Any = Any().also { owner = it }
    fun retire() { owner = null }
    fun current(id: Any) = owner === id
}

internal fun shouldDetachPicture(bound: Any?, retired: Any) = bound === retired

/** The optional monitor must never prevent a valid mix-minus from starting or force a new lease. */
internal suspend fun subscribeReturnTracks(optional: Boolean, sound: suspend () -> Unit, picture: suspend () -> Unit) {
    if (!optional) { picture(); sound(); return }
    sound()
    try { picture() } catch (e: kotlinx.coroutines.CancellationException) { throw e }
    catch (_: Exception) { /* Keep audio. The next lease will offer a fresh catalog. */ }
}

/** Required catalog video must render first, even before its decoder exists. */
internal fun audioEstablishesLive(optionalPicture: Boolean, expectsPicture: Boolean) = optionalPicture || !expectsPicture
