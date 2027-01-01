package studio.conspect.cast.tv.live.service

import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import studio.conspect.cast.tv.iso.IsoCapacity
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.live.media.EncodedUnit
import studio.conspect.cast.tv.live.media.LiveAudioEncoder
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.media.LiveVideoEncoder
import studio.conspect.cast.tv.live.media.PublishClock
import studio.conspect.cast.tv.live.media.encoderInstances
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.moq.PublishView
import studio.conspect.cast.tv.live.session.Encoding
import studio.conspect.cast.tv.live.session.LegId
import studio.conspect.cast.tv.live.session.LegState
import studio.conspect.cast.tv.live.session.LiveSupervisor
import studio.conspect.cast.tv.live.session.Notice
import studio.conspect.cast.tv.live.session.PersonReason
import studio.conspect.cast.tv.live.session.RenewOutcome
import studio.conspect.cast.tv.live.session.SupEffect
import studio.conspect.cast.tv.live.session.SupEvent
import studio.conspect.cast.tv.live.session.VideoStep

/** A picture source the rig drives (the camera adapter, or a synthetic pattern in tests). */
internal interface VideoSource {
    /** Clock of the frame timestamps (camera SENSOR_INFO_TIMESTAMP_SOURCE: REALTIME is BOOTTIME). */
    val domain: PublishClock.Domain
    /** The camera's SENSOR_ORIENTATION and facing, or null for a source that is upright already (a test pattern). */
    val sensorDeg: Int? get() = null
    val front: Boolean get() = false
    /** The camera in use and the device's cameras (none for a pattern: no switch). */
    val cameraId: String? get() = null
    val cameras: List<Cam> get() = emptyList()
    /** Frames a second the camera really delivers (null: not known yet, or a pattern). */
    val deliveredFps: Double? get() = null
    /** The screen's line for a camera that has been slower than the rate for a while, or null. */
    val slowCamera: String? get() = null
    /** Choose the camera the next [start] opens; called only while stopped. */
    fun select(id: String) {}
    /**
     * GL path (lead, #1070 GL outline): the camera writes into [surface] (the fan-out's ingest SurfaceTexture) instead
     * of YUV images, and only it: the preview is the fan-out's stream then. [sized] gets the capture size chosen, so
     * the ingest buffers match it. False: this source has no surface mode (a pattern), and the rig keeps YUV.
     */
    fun startToSurface(surface: android.view.Surface, cfg: LiveVideoConfig, sized: (Int, Int) -> Unit,
                       failed: (Exception) -> Unit): Boolean = false
    /** GL mode: each frame's sensor time, as ingest saw it (the source's rate line counts these). */
    fun glFrame(timestampNs: Long) {}
    /** Start delivering frames into [encoder]; [failed] restarts this source only. */
    fun start(encoder: studio.conspect.cast.tv.live.media.FrameSink, cfg: LiveVideoConfig, failed: (Exception) -> Unit)
    fun stop()
}

/** A sound source (the mic, or a tone in tests): 1024-sample 48 kHz mono blocks stamped in CLOCK_MONOTONIC ns. */
/**
 * The engine's return to the phone (#1070 (a)): the mix-minus output for this source, played at the live edge. The
 * engine makes the mix-minus; the app never plays programme sound that contains its own mic. Sound first; the picture
 * goes to the screen's picture-in-picture surface when one is shown ([ReturnPreview]).
 */
internal interface ReturnLeg {
    fun start()
    fun stop()
    fun resume() {}
    fun networkChanged() {}
    val state: LegState? get() = null
    /** The return is playing (media flowing). */
    val playing: Boolean
}

internal interface AudioSource {
    fun start(sink: (ShortArray, Long) -> Unit, failed: (Exception) -> Unit)
    fun stop()
    /** The last block's meter level 0..[MicLevel.STEPS]. */
    val level: Int get() = 0
}

/**
 * The media side of [LiveService] (owner decision, #1070): sources, encoders and the MoQ publisher, each restarted
 * on its own when it fails ([PartRestarter]); the publisher's own supervisor never gives up. The mic is gated, not
 * closed, when muted or taken by a call, so it comes back without a new capture start. Heat and battery lower the
 * quality through [deviceStep]; storage full closes the ISO elsewhere and changes nothing here.
 */
internal class LiveRig(
    private val video: VideoSource?,
    private val audio: AudioSource?,
    private val cfg: LiveVideoConfig,
    private val publisherFor: (wantVideo: Boolean, wantAudio: Boolean, asc: () -> ByteArray?, keyframe: () -> Unit,
        onView: (PublishView) -> Unit, spec: PublishSpec) -> MoqPublisher,
    private val onChanged: () -> Unit,
    private val nowMs: () -> Long = SystemClock::elapsedRealtime,
    /**
     * Session renewal for a SESSION hold (the engine no longer knows our session): the connected flow gets a fresh
     * grant and session and reports the outcome. Called on the rig thread; must not block it (post the work). Null:
     * no account flow (tests, lab), so a session hold is retried by the supervisor's slow timer only.
     */
    private val renewSession: ((done: (RenewOutcome, PersonReason?) -> Unit) -> Unit)? = null,
    /** The return leg for an intent with the return on; null: no return output for this source (none is faked). */
    private val returnFor: ((onChanged: () -> Unit) -> ReturnLeg?)? = null,
    /** The ISO take for an intent with the ISO on (#1070 (b)); null: this rig records none. */
    private val isoFor: IsoTakeFactory? = null,
    /** The ISO take's size; null: 1280x720 at the live rate (a lab override proves encoder headroom, lead item 3). */
    isoConfig: LiveVideoConfig? = null,
    private val onPublishHeld: (() -> Unit)? = null,
    internal val sourceGrants: studio.conspect.cast.tv.live.account.PublishObject? = null,
    override val accountOwner: String? = null,
) : MediaRig {
    /** Opens the store reservation and the recorder for one take; [IsoTake.close] publishes it. */
    internal fun interface IsoTakeFactory {
        /** Called on the rig thread; [ready] gets the take (or null, with the reason in [failed]) on any thread. */
        fun open(microphone: Boolean, cfg: LiveVideoConfig, stamp: (Long) -> Long?, ready: (IsoTake?) -> Unit, failed: (String) -> Unit)
    }
    internal interface IsoTake {
        fun frame(image: android.media.Image)
        fun frameFilled(ns: Long, waitMs: Long, fill: (Array<android.media.Image.Plane>) -> Unit)
        fun pcm(block: ShortArray, us: Long)
        /** Blocking: closes the file and publishes it. Called off the rig thread. */
        fun close(status: IsoClipStore.Status)
        fun close(status: IsoClipStore.Status, onPublished: (Boolean) -> Unit) {
            close(status)
            onPublished(true)
        }
        fun closeAfterFault(done: () -> Unit) {
            close(IsoClipStore.Status.INTERRUPTED)
            done()
        }
        val framesDropped: Long
        val bytes: Long
        /** The take's size on disk now (what [isoRecording] is judged by, with [written]). */
        val fileBytes: Long get() = bytes
        /** Free bytes on the same filesystem as the reservation, not the app's unrelated default volume. */
        val storageFreeBytes: Long? get() = null
        /** Samples the file thread has taken into the take (progress between fragments). */
        val written: Long get() = fileBytes
        val picturesEncoded: Long? get() = null
        /** Completed, synced media fragments. The file header does not count. */
        val fragments: Int get() = 0
        /** The active microphone reported a failure. */
        fun micFailed() {}
        /** The take lost sound and must be published as incomplete. */
        val soundLost: Boolean get() = false
        /** Frames offered by the camera, frames the ISO encoder refused (no free input), samples written (item 8). */
        fun flushPressure() = Unit
        val stats: String get() = ""
        /** Set by the rig: the recorder faulted (any thread). The rig closes this take and opens a new one. */
        var onFault: (() -> Unit)?
            get() = null
            set(@Suppress("UNUSED_PARAMETER") v) {}
    }
    @Volatile private var iso: IsoTake? = null
    private val isoLifecycle = IsoLifecycle()
    private var isoWantedIntent: LiveIntent? = null
    private var isoThen: (() -> Unit)? = null
    private var isoOpenFailed: ((String) -> Unit)? = null
    private var isoGeneration: Long? = null
    /** The ISO is recording now (REC on the screen). */
    val isoRecording: Boolean get() = iso != null && growth?.stalled == false
    @Volatile private var growth: IsoGrowth? = null
    /** Why the running take is stalled, or null. */
    val isoStall: IsoStall? get() = growth?.stall
    /** Called on the rig thread once per reason when the ISO stops recording as it should; the service alerts audibly. */
    @Volatile var onIsoStalled: ((IsoStall) -> Unit)? = null
    @Volatile var onIsoStartFailed: ((String) -> Unit)? = null
    @Volatile var onIsoStorageFull: (() -> Unit)? = null
    private val isoFaultRetry = IsoFaultRetry()
    private val watchIsoRunnable = Runnable { watchIso() }
    private fun watchIso() {
        val take = iso ?: return
        val g = growth ?: return
        val free = runCatching { take.storageFreeBytes }.getOrElse { e ->
            android.util.Log.w("LiveRig", "ISO capacity probe failed: ${e.javaClass.simpleName}")
            null
        }
        val audioBits = if (isoWantedIntent?.mic == true) IsoCapacity.AUDIO_BITS.toLong() else 0L
        if (free != null && IsoCapacity.mustStop(free, isoCfg.bitrateBps.toLong() + audioBits)) {
            android.util.Log.w("LiveRig", "ISO stopped at capacity safety floor")
            stopIsoForStorage(take)
            onIsoStorageFull?.invoke()
            onChanged()
            return
        }
        val fragments = take.fragments
        // Arguments are read in order: what was handed over after what was written, so a sample between is not a backlog.
        val report = g.sample(nowMs(), take.fileBytes, take.written, fragments, take.picturesEncoded, take.bytes)
        val stall = g.stall
        val shown = IsoStall.of(isoProblem)
        if (stall != null && (report || (shown != null && shown != stall))) {
            isoProblem = stall.problem
            android.util.Log.w("LiveRig", "iso stalled reason=${stall.name.lowercase()} bytes=${take.fileBytes} written=${take.written} ${take.stats}")
            if (report) onIsoStalled?.invoke(stall)
            onChanged()
        } else if (stall == null && shown != null) {
            isoProblem = if (g.pictureLost) "ISO video has gaps · the take is incomplete" else null
            onChanged()
        }
        // Every 5 s: the take's counters, for the emulator rounds that have no instrumentation (iso-kill, headroom).
        take.flushPressure() // Only the service watchdog logs; a killed process cannot run normal teardown.
        if (++isoTicks % 5 == 0) android.util.Log.i("LiveRig", "iso stats ${take.stats}")
        if (take.soundLost && isoProblem == null) {
            isoProblem = "ISO sound has gaps · the take is kept, marked incomplete"
            android.util.Log.w("LiveRig", "iso sound lost ${take.stats}")
            onChanged()
        }
        h.postDelayed(watchIsoRunnable, 1_000)
    }

    private fun stopIsoForStorage(take: IsoTake) {
        if (iso !== take) return
        isoProblem = "Not enough free space for the ISO"
        stopIsoForTake(take, IsoClipStore.Status.LOW_SPACE)
    }

    // Storage stops and faults can detach takes before the controller's StopIso reaches this handler.
    private val closingTakes = IsoClosures()

    /** One camera/encoder teardown policy for user stop and storage stop; never touch supervisor ownership. */
    private fun stopIsoForTake(take: IsoTake?, status: IsoClipStore.Status, saved: () -> Unit = {}) {
        isoWantedIntent = null
        isoThen = null
        isoOpenFailed = null
        isoLifecycle.stop()
        isoGeneration = null
        isoRestartPending?.let(h::removeCallbacks); isoRestartPending = null
        isoFaultRetry.cancel()
        h.removeCallbacks(watchIsoRunnable)
        if (take == null) {
            closingTakes.afterCurrent(saved)
            if (publisher != null && liveVideoWanted()) startVideo()
            else if (publisher == null) stopAll()
            else stopCamera()
            onChanged()
            return
        }
        val finalStatus = if (growth?.pictureLost == true) IsoClipStore.Status.INTERRUPTED else status
        iso = null
        growth = null
        val complete = closingTakes.begin()
        closingTakes.afterCurrent(saved)
        Thread({
            take.close(finalStatus) { published ->
                complete()
                h.post {
                    if (!published && iso == null && !isoLifecycle.wanted) {
                        isoProblem = LiveNotifications.ISO_SAVE_FAILURE
                    }
                    onChanged()
                }
            }
        }, "rig-iso-close").start()
        if (publisher == null) stopAll()
        else if (venc == null) stopCamera()
        else if (cameraOn) { stopCamera(); startVideo() }
        onChanged()
    }
    /** The ISO take's frame counters (diagnostics): offered by the camera vs refused by the encoder vs written. */
    val isoStats: String get() = iso?.stats ?: "none"
    /** Why the ISO could not start or stopped early, in plain words, or null. */
    @Volatile var isoProblem: String? = null
        private set
    /**
     * ISO capture: the camera runs at this size while the ISO records, and live encodes from the same frames at its
     * own (step) size. 1280x720 at [IsoCapacity.VIDEO_BITS] (5 Mb/s, twice live's full rate): the size every Camera2
     * device lists for a YUV stream next to a preview, and what the standalone ISO records. 1080p is a later step.
     */
    private val isoCfg = isoConfig ?: LiveVideoConfig(1280, 720, cfg.fps, studio.conspect.cast.tv.iso.IsoCapacity.VIDEO_BITS)
    private var isoTicks = 0
    private var returnLeg: ReturnLeg? = null
    /** The return is playing: the screen shows the PiP and "Return on" as active only then. */
    val returnPlaying: Boolean get() = returnLeg?.playing == true
    /** A return output exists for this source (the slot can be offered). */
    val returnAvailable: Boolean get() = returnFor != null
    /** Clears every hold while live (#1070): the legs redial ordinary failures, the supervisor what a redial cannot. */
    private val supervisor = LiveSupervisor(
        // Every rung at the configured rate (owner rule, #1156): smaller, never slower.
        videoLadder = if (video != null) stepLadder(cfg).map { VideoStep(it.width, it.height, it.fps) } else emptyList(),
        wantAudio = audio != null)
    /** What the supervisor allows the publisher to send now (a step down after an encoding hold). */
    @Volatile private var encoding: Encoding? = null
    // Null after Stop live, even if the rig still owns the camera and mic for ISO.
    @Volatile private var lastIntent: LiveIntent? = null

    private fun liveActive() = running && lastIntent != null
    /** The supervisor's notices for the live screen and notification (Renewing, SignInNeeded, AudioOnly, ...). */
    @Volatile var notices: Set<Notice> = emptySet()
        private set

    /** Why sending is held for a person, if it is ([Notice.Person] on the publish leg). */
    val personHold: studio.conspect.cast.tv.live.session.PersonReason?
        get() = notices.filterIsInstance<Notice.Person>().firstOrNull { it.leg == LegId.PUBLISH }?.reason
    /** The last lease was refused because another device holds the source. */
    val otherDevice: Boolean get() = view?.otherDevice == true
    /** The mic meter 0..8 (from the mic source when it measures; 0 otherwise). */
    val micLevel: Int get() = audio?.level ?: 0
        /** The publish leg is held for a new session (the engine ended or forgot ours): nothing reaches the studio. */
    val sessionLost: Boolean get() = (view?.leg as? LegState.Held)?.kind == studio.conspect.cast.tv.live.session.HoldKind.SESSION
    private val thread = HandlerThread("live-rig").apply { start() }
    /** Fault boundary: a throw in one rig step drops that step (logged); the rig thread and every source keep running. */
    private val h: Handler = studio.conspect.cast.tv.live.media.GuardedHandler(thread.looper, "rig")
    private var publisher: MoqPublisher? = null
    /** The live video encoder going out; during a size step a second one is fed beside it ([swap]). */
    private val venc: LiveVideoEncoder? get() = swap.current
    private val swap = studio.conspect.cast.tv.live.media.EncoderSwap<LiveVideoEncoder>(
        release = { it.release() }, requestKey = { it.requestKeyframe() }, nowMs = { nowMs() },
        onHandoff = { o ->
            android.util.Log.i("LiveRig", "size step handed over in ${o.overlapMs} ms gap_us=${o.gapUs} forced=${o.forced}")
            handedOver()
        })
    @Volatile private var aenc: LiveAudioEncoder? = null
    private val vRestart = PartRestarter()
    private val aRestart = PartRestarter()
    @Volatile private var micGate = true
    @Volatile private var running = false
    @Volatile private var view: PublishView? = null
    // Access only on the rig thread, including inside posted publisher callbacks.
    private var publisherOwner: Any? = null
    @Volatile var step: DeviceStep = DeviceStep.FULL
        private set
    private var clock: PublishClock? = null
    /** Sender-side lateness: the largest capture-to-send delay of an audio frame since the last [takeAudioLagMs]. */
    private val audioLagMs = java.util.concurrent.atomic.AtomicLong(0)
    fun takeAudioLagMs(): Long = audioLagMs.getAndSet(0)
    fun videoBusyDrops(): Long = venc?.droppedBusy ?: 0
    private var loadOf: LiveVideoEncoder? = null
    private var loadBusy = 0L
    private var loadOffered = 0L

    /** Since the last call: (frames refused for a busy encoder, frames offered). A rebuilt encoder starts at zero. */
    fun takeVideoLoad(): Pair<Long, Long> {
        val e = venc ?: return 0L to 0L
        if (e !== loadOf) { loadOf = e; loadBusy = 0; loadOffered = 0 }
        val busy = e.droppedBusy; val offered = e.offered
        return ((busy - loadBusy) to (offered - loadOffered)).also { loadBusy = busy; loadOffered = offered }
    }

    override val sending: Boolean get() = view?.sending == true
    /** The live leg's round trip (ms) and the engine's tally wire value, for the screen. */
    val rttMs: Long? get() = view?.rttMs
    val tally: String get() = view?.tally ?: "unknown"

    override fun start(intent: LiveIntent) = h.post {
        if (running) return@post
        running = true
        clock = PublishClock(System.nanoTime(), SystemClock.elapsedRealtimeNanos() - System.nanoTime())
        val wantVideo = intent.camera && video != null
        val wantAudio = intent.mic && audio != null
        lastIntent = intent
        startPublisher(wantVideo, wantAudio)
        // With the ISO on, the camera starts once the take is open, whether or not live sends video.
        if (intent.iso && video != null && isoFor != null) {
            isoWantedIntent = intent
            isoOpenFailed = { why -> onIsoStartFailed?.invoke(why) }
            isoThen = { if (running && isoWantedIntent != null) startVideo() }
            startIso(intent.mic && audio != null)
        } else {
            if (intent.iso) {
                val reason = if (video == null) "No camera available for ISO recording" else "ISO recorder unavailable"
                isoProblem = reason
                onIsoStartFailed?.invoke(reason)
            }
            if (wantVideo) startVideo()
        }
        if (wantAudio) startAudio()
        if (intent.returnOn) startReturn()
    }.let {}

    private fun startReturn() {
        if (returnLeg != null) return
        val callback = java.util.concurrent.atomic.AtomicReference<ReturnLeg?>()
        val result = returnFor?.invoke {
            h.post {
                callback.get()?.let { source ->
                    source.state?.let { returnChanged(source, it) }
                    if (returnLeg === source) onChanged()
                }
            }
        } ?: return
        callback.set(result)
        returnLeg = result
        result.start()
        result.state?.let { returnChanged(result, it) }
        onChanged()
    }

    /** The person turned the return on or off while live; sending is untouched either way. */
    fun returnOn(on: Boolean) = h.post {
        if (!liveActive() || (on && returnLeg != null) || (!on && returnLeg == null)) return@post
        if (on) {
            apply(supervisor.on(SupEvent.PersonDecided(LegId.RETURN, nowMs())))
            startReturn()
        } else { returnLeg?.stop(); returnLeg = null }
        onChanged()
    }.let {}

    /** The display's rotation (0..3) now: the turn the receiver needs follows how the phone is held. */
    @Volatile private var displayQuarter = 0
    /** The clockwise turn sent in the catalog (hang video.rotation), so the receiver's picture is upright. */
    val sentRotation: Int get() = video?.sensorDeg?.let {
        studio.conspect.cast.tv.iso.camera.recordingRotation(it, displayQuarter, video.front) } ?: 0
    fun displayRotated(quarter: Int) = h.post {
        displayQuarter = ((quarter % 4) + 4) % 4
        publisher?.rotate(sentRotation)
    }.let {}

    private fun startPublisher(wantVideo: Boolean, wantAudio: Boolean) {
        val spec = PublishSpec(encoding?.format ?: studio.conspect.cast.tv.live.session.VideoFormat.AVC3,
            videoConfig = { venc?.avcC }, currentSize = { venc?.cfg?.let { it.width to it.height } })
        val owner = Any()
        val next = publisherFor(wantVideo, wantAudio, { aenc?.asc }, { venc?.requestKeyframe() }, { v ->
            h.post {
                if (!running || publisherOwner !== owner) return@post
                val was = view
                if (was != null && v.sequence <= was.sequence) return@post
                view = v
                if (was?.leg != v.leg) legChanged(v.leg)
                fun accepted(status: PublishView?) = status?.sending == true &&
                    (!wantVideo || status.video) && (!wantAudio || status.audio)
                if (publisherOwner === owner && accepted(v) && !accepted(was)) {
                    supervisorEvent(SupEvent.PublishAccepted(nowMs()))
                }
                if (publisherOwner === owner && (was?.sending != v.sending || was?.otherDevice != v.otherDevice ||
                        was?.video != v.video || was?.audio != v.audio)) onChanged()
            }
        }, spec)
        publisherOwner = owner
        view = null
        publisher = next
        next.rotate(sentRotation)
        next.start()
    }

    private fun stopPublisher() {
        publisherOwner = null
        view = null
        val old = publisher
        publisher = null
        old?.stop()
    }

    /** Rig thread. The publish leg's state into the supervisor; its effects back onto the rig. */
    /** Interactive sign-in finished: the supervisor renews the held session and resumes (same destination). */
    fun signedIn() = h.post { supervisorEvent(SupEvent.SignedIn(nowMs())) }.let {}

    private fun supervisorEvent(event: SupEvent) {
        if (liveActive()) apply(supervisor.on(event))
    }

    private fun legChanged(leg: LegState) {
        if (!liveActive()) return
        val fx = when (leg) {
            is LegState.Held -> supervisor.on(SupEvent.LegHeld(LegId.PUBLISH, leg.failure, leg.kind, nowMs()))
            is LegState.Live -> supervisor.on(SupEvent.LegLive(LegId.PUBLISH, nowMs()))
            else -> emptyList()
        }
        apply(fx)
    }

    /** Rig thread. Only the currently enabled return instance may affect supervisor state. */
    private fun returnChanged(source: ReturnLeg, leg: LegState) {
        if (!liveActive() || returnLeg !== source) return
        val fx = when (leg) {
            is LegState.Held -> supervisor.on(SupEvent.LegHeld(LegId.RETURN, leg.failure, leg.kind, nowMs()))
            is LegState.Live -> supervisor.on(SupEvent.LegLive(LegId.RETURN, nowMs()))
            else -> emptyList()
        }
        apply(fx)
    }

    private fun apply(fx: List<SupEffect>) {
        for (e in fx) when (e) {
            SupEffect.RenewSession -> renewSession?.invoke { outcome, person ->
                h.post { supervisorEvent(SupEvent.Renewed(outcome, nowMs(), person)) }
            } ?: h.postDelayed({ supervisorEvent(SupEvent.Renewed(RenewOutcome.BACKEND_UNREACHABLE, nowMs())) }, 0)
            is SupEffect.Reconfigure -> reconfigure(e.encoding)
            is SupEffect.Resume -> when (e.leg) {
                LegId.PUBLISH -> publisher?.resume()
                LegId.RETURN -> returnLeg?.resume()
            }
            is SupEffect.ScheduleTick -> h.postDelayed({ supervisorEvent(SupEvent.Tick(nowMs())) },
                maxOf(0L, e.atMs - nowMs()))
        }
        val n = supervisor.notices
        if (n != notices) {
            if (n.any { it is Notice.Person && it.leg == LegId.PUBLISH }) onPublishHeld?.invoke()
            notices = n
            onChanged()
        }
    }

    /**
     * An encoding step from the supervisor: make before break. The new publisher (and video encoder) starts while the
     * old one still sends whatever it can, then the old one stops.
     */
    private fun reconfigure(e: Encoding) {
        if (!liveActive()) return
        val intent = lastIntent ?: return
        encoding = e
        val old = publisher
        val wantVideo = intent.camera && video != null && e.video != null
        val wantAudio = intent.mic && audio != null && e.audio
        stopVideo()
        startPublisher(wantVideo, wantAudio)
        try {
            if (wantVideo) startVideo()
        } finally {
            // Once replaced, the old publisher has no owner even if codec construction throws.
            old?.stop()
        }
    }

    /**
     * The camera. Live and the ISO share it (one Camera2 session, the camera gate held once): with the ISO on, the
     * camera captures at the ISO size, every frame goes to the ISO encoder, and the live encoder takes the same frame
     * at its own (step) size. A live step down rebuilds only the live encoder, and the camera keeps running.
     */
    private var cameraOn = false
    private val fanOut = object : studio.conspect.cast.tv.live.media.FrameSink {
        override fun offer(image: android.media.Image, active: () -> Boolean): Boolean {
            frameArrived()
            iso?.frame(image)
            var took = false
            for (e in swap.targets()) took = e.offer(image, active) or took
            return took
        }
        override fun offerFilled(timestampNs: Long, active: () -> Boolean, waitMs: Long, fill: (Array<android.media.Image.Plane>) -> Unit): Boolean {
            frameArrived()
            val budget = studio.conspect.cast.tv.live.media.FrameBudget(waitMs)
            iso?.frameFilled(timestampNs, budget.isoWaitMs(), fill)
            var took = false
            for (e in swap.targets()) took = e.offerFilled(timestampNs, active, budget.remainingMs(), fill) or took
            return took
        }
    }

    /** Camera thread: the first frame after a switch opened a camera ends the switch on the rig thread. */
    private fun frameArrived() {
        if (!awaitingFrame) return
        awaitingFrame = false
        h.post { if (running) switcher.frame(nowMs())?.let(::switchEnded) }
    }

    internal fun liveVideoWanted() = running && video != null && step != DeviceStep.AUDIO_ONLY &&
        encoding?.let { it.video == null } != true && lastIntent?.camera == true

    private fun startVideo() {
        if (!running || video == null) return
        if (liveVideoWanted()) {
            if (venc == null) {
                try {
                    swap.set(newEncoder(configFor(step)))
                    vRestart.started(nowMs()) // an encoder-only rebuild: the camera is already on
                } catch (e: Exception) {
                    // Retry only the live encoder; an ISO take still needs the camera now.
                    videoEncoderFailed(e)
                }
            }
        }
        if ((venc != null || iso != null || isoLifecycle.wanted) && !cameraOn) {
            cameraOn = true
            // Without an ISO the camera runs at the full live size: a device step then changes only the encoder
            // (make before break, no camera restart); a smaller encoder takes scaled frames.
            video.start(fanOut, if (iso != null || isoLifecycle.wanted) isoCfg else configFor(DeviceStep.FULL)) { e -> h.post { videoFailed(e) } }
            vRestart.started(nowMs())
        }
        isoRestartPending?.takeIf { cameraOn }?.let { retry ->
            h.removeCallbacks(retry)
            h.post(retry)
        }
    }

    /**
     * One live video encoder at [c]. Its units go out through [swap] (only the encoder in use reaches the wire). A
     * failure of the one being handed over to drops it; the one in use is rebuilt.
     */
    private fun newEncoder(c: LiveVideoConfig): LiveVideoEncoder {
        val clk = checkNotNull(clock)
        val track = clk.Track() // each encoder drains on its own thread: one track per encoder instance
        val v = checkNotNull(video)
        var self: LiveVideoEncoder? = null
        // The clock of the camera in use, read per frame: a switch may bring a camera with another clock.
        return LiveVideoEncoder(c, { ns -> track.stamp(clk.toUs(ns, v.domain)) }, { u: EncodedUnit ->
            val e = self ?: return@LiveVideoEncoder
            val sourceConfig = e.avcC // capture before EncoderSwap can hold the unit
            swap.output(e, u.ptsUs, u.key) {
                publisher?.video(u, sourceConfig); lastVideoMs = nowMs()
                // Pictures flow again: a camera failure from before is over (one state for the screen: lead, font 2.0).
                if (failure?.startsWith("Camera") == true) failure = null
            }
        }, onError = { e -> h.post {
            val enc = self
            if (enc != null && enc === swap.next) {
                // The replacement failed during a hand-off: the working encoder stays; the step is tried again later.
                swap.dropNext(enc)
                swap.current?.let { stepFailed(it, configFor(step), "the new encoder failed: ${e.javaClass.simpleName}") }
            } else if (enc === swap.current) videoEncoderFailed(e)
        } })
            .also { self = it }
    }

    /** When a picture / a sound unit was last handed to the connection (rig clock), or null before the first one. */
    @Volatile private var lastVideoMs: Long? = null
    @Volatile private var lastAudioMs: Long? = null

    /**
     * Lead (run 51890651300: "Sending camera + mic" for 30 s with the camera dead): per medium the person asked for,
     * null while it is handed to the connection, else why it stopped. A medium stops once nothing new went out for
     * [MediaFlow.STALE_MS]; before its first unit nothing is claimed (the screen says Connecting then).
     */
    fun stopped(): MediaFlow.Stopped {
        val i = lastIntent ?: return MediaFlow.Stopped(null, null)
        val now = nowMs()
        val status = view
        val camera = MediaFlow.confirmedReason(i.camera, liveVideoWanted(), status?.sending == true && status.video,
            lastVideoMs, now, failure?.takeIf { it.startsWith("Camera") } ?: "no picture from the camera")
        val mic = MediaFlow.confirmedReason(i.mic, running && audio != null && encoding?.audio != false,
            status?.sending == true && status.audio, lastAudioMs, now,
            failure?.takeIf { it.startsWith("Microphone") } ?: "no sound from the microphone")
        return MediaFlow.Stopped(camera, mic)
    }

    /** The last camera or mic failure, in plain words ([SourceFailure]). Cleared when media is sent. */
    @Volatile override var failure: String? = null
        private set

    private fun videoFailed(e: Exception) {
        // The camera a switch just opened failed: back to the previous one, the broadcast's picture stays.
        if (switcher.busy) { awaitingFrame = false; switcher.failed(nowMs())?.let(::switchEnded); return }
        failure = SourceFailure.camera(e)
        stopCamera()
        swap.set(null)
        val delay = vRestart.failed(nowMs())
        h.postDelayed({ startVideo() }, delay)
        isoRestartPending?.let { retry -> h.postDelayed(retry, delay) }
    }

    /** The live video encoder failed: only it is rebuilt; the camera (and the ISO it feeds) keeps running. */
    private fun videoEncoderFailed(e: Exception) {
        android.util.Log.w("LiveRig", "video encoder failed: ${e.javaClass.simpleName}")
        swap.set(null)
        h.postDelayed(::startVideo, vRestart.failed(nowMs()))
    }

    /**
     * Debug lab stress (lead, run 51959080246): rebuild one part now, through the same release and start paths as a
     * failure but without the restart backoff, while the camera keeps delivering frames. "encoder": the live video
     * encoder; "camera": the camera source (both encoders keep theirs); "iso": a new ISO take.
     */
    internal fun labRestart(part: String) = h.post {
        if (!running) return@post
        when (part) {
            "encoder" -> { swap.set(null); startVideo() }
            "camera" -> { stopCamera(); startVideo() }
            // A quick front/back switch: the next start opens the other camera (lab only; see CameraVideoSource).
            "switch" -> { (video as? CameraVideoSource)?.labOtherCamera(); stopCamera(); startVideo(); publisher?.rotate(sentRotation) }
            "iso" -> iso?.let { t ->
                val token = isoLifecycle.restart()
                h.removeCallbacks(watchIsoRunnable)
                iso = null; growth = null
                isoGeneration = null
                Thread({ t.close(IsoClipStore.Status.INTERRUPTED) }, "rig-iso-close").start()
                isoOpenFailed = { why -> onIsoStartFailed?.invoke(why) }
                isoThen = null
                isoWantedIntent?.let { startIso(it.mic && audio != null, token) }
            }
        }
        android.util.Log.i("LiveRig", "lab restart $part")
    }

    /** The camera in use (null without one) and whether a switch is possible now (two cameras, no ISO take). */
    val cameraId: String? get() = video?.cameraId
    private val isoBlocksSwitch: Boolean get() = cameraRequiredForIso(iso != null, isoLifecycle.wanted)
    val canSwitch: Boolean get() = video != null && CameraChoice.switchable(video.cameras) && !isoBlocksSwitch && !switcher.busy
    /** The camera gives fewer frames than the configured rate (low light), said on the screen (#1156). */
    val lowLight: String? get() = video?.slowCamera
    /** A switch is under way (the button waits: lead, five fast taps end on one camera). */
    val switching: Boolean get() = switcher.busy
    /** The last switch fell back to the previous camera, said once until the next tap. */
    val switchNotice: String? get() = switcher.notice
    private val switcher = CameraSwitch()
    /** Set when a switch opens a camera; the first frame from it ends the switch (camera thread → rig thread). */
    @Volatile private var awaitingFrame = false

    /**
     * The person's camera switch while live (lead, #1070): only the camera restarts, on the other side. The live
     * encoder, its size and rate, the publisher and the mic carry on: sound is never interrupted and the encoder
     * resamples a camera that cannot give the sent size. The catalog's turn follows the new sensor. Refused while an
     * ISO take opens or records: its file has one orientation and size. Rig thread.
     */
    fun switchCamera() = h.post {
        val v = video ?: return@post
        if (!running || isoBlocksSwitch) return@post
        // One switch at a time: a tap while one is under way does nothing (no queue of restarts).
        val to = switcher.tap(v.cameras, v.cameraId, nowMs()) ?: return@post
        cancelStepRetry()
        openCamera(v, to.id)
        h.postDelayed({ if (running) switcher.tick(nowMs())?.let(::switchEnded) }, CameraSwitch.TIMEOUT_MS)
        onChanged()
    }.let {}

    private fun openCamera(v: VideoSource, id: String) {
        stopCamera()
        v.select(id)
        awaitingFrame = true
        startVideo()
        publisher?.rotate(sentRotation)
        venc?.requestKeyframe()
    }

    /**
     * Rig thread. A switch ended: on its first frame (the new camera is in use), or on the new camera failing or
     * giving no frame within 2 s: then back to the previous camera, the live picture comes from it again and the
     * screen says so. lastIntent follows the camera really in use. The time is from the tap to the first frame (lead:
     * real phones take 0.5-1.5 s; the probe's 1 s limit is for the emulator).
     */
    private fun switchEnded(d: CameraSwitch.Done) {
        val v = video ?: return
        if (!d.ok) openCamera(v, d.from.id)
        lastIntent = lastIntent?.copy(cameraId = d.inUse.id)
        // A size step the switch cancelled is taken up again now (it reads the current step).
        val c = configFor(step)
        venc?.let { if (it.cfg.width != c.width || it.cfg.height != c.height) applyStep() }
        if (d.ok) android.util.Log.i("LiveRig", "camera switched front=${v.front} rotation=$sentRotation in ${d.ms} ms")
        else android.util.Log.w("LiveRig", "camera switch failed after ${d.ms} ms; back to front=${d.from.front}")
        onChanged()
    }

    /** Live video only: the camera stays on while the ISO records. */
    private fun stopVideo() {
        if (!cameraRequiredForIso(iso != null, isoLifecycle.wanted)) stopCamera()
        swap.set(null)
    }

    private fun stopCamera() {
        if (cameraOn) runCatching { video?.stop() }
        cameraOn = false
    }

    private fun startAudio() {
        if (!running || audio == null) return
        val clk = checkNotNull(clock)
        try {
            if (aenc == null && lastIntent?.mic == true && publisher != null) aenc = audioEncoder(clk)
        } catch (e: Exception) {
            // Keep the microphone available to ISO while the live encoder retries.
            audioEncoderFailed(e)
        }
        audio.start({ pcm, ns ->
            val us = clk.toUs(ns, PublishClock.Domain.MONOTONIC)
            if (us >= 0) {
                // The ISO keeps the real mic while live is muted ("Muted for live · still recording to ISO"). During
                // a phone call it records silence (a call is not the person's to record), never a hole.
                iso?.pcm(if (inCallForIso) ShortArray(pcm.size) else pcm, us)
                if (lastIntent?.mic == true) aenc?.push(if (micGate) pcm else ShortArray(pcm.size), us)
            }
        }) { e -> h.post { audioFailed(e) } }
        aRestart.started(nowMs())
    }

    private fun audioEncoder(clk: PublishClock): LiveAudioEncoder {
        lateinit var owner: LiveAudioEncoder
        owner = LiveAudioEncoder(64_000, { u ->
            publisher?.audio(u); lastAudioMs = nowMs()
            val lag = (clk.toUs(System.nanoTime(), PublishClock.Domain.MONOTONIC) - u.ptsUs) / 1000
            audioLagMs.accumulateAndGet(lag, ::maxOf)
        }, {}) { e -> h.post { if (aenc === owner) audioEncoderFailed(e) } }
        return owner
    }

    /** The live audio encoder failed: only it is rebuilt; the mic (and the ISO's sound) keeps running. */
    private fun audioEncoderFailed(e: Exception) {
        android.util.Log.w("LiveRig", "audio encoder failed: ${e.javaClass.simpleName}")
        aenc?.release(); aenc = null
        h.postDelayed({
            val clk = clock
            if (running && aenc == null && clk != null && lastIntent?.mic == true && publisher != null) {
                try {
                    aenc = audioEncoder(clk)
                    aRestart.started(nowMs()) // an encoder-only rebuild: the mic is already on
                } catch (retry: Exception) {
                    audioEncoderFailed(retry)
                }
            }
        }, aRestart.failed(nowMs()))
    }

    private fun audioFailed(e: Exception) {
        if (failure == null) failure = SourceFailure.mic(e)
        runCatching { audio?.stop() }
        iso?.micFailed() // after the stop: no block of the failed mic follows it
        aenc?.release(); aenc = null
        h.postDelayed(::startAudio, aRestart.failed(nowMs()))
    }

    /** Muted or in a call: silence keeps the audio track continuous, so nothing re-negotiates when it comes back. */
    override fun micLive(on: Boolean) { micGate = on }

    /** In a call the ISO records silence too (the person's call is not theirs to record). */
    @Volatile private var inCallForIso = false
    override fun callActive(on: Boolean) { inCallForIso = on }

    /** Rig thread. Reserve and open; the camera starts at ISO size once the take is ready. */
    private fun startIso(microphone: Boolean, generation: Long = isoLifecycle.start()) {
        val factory = isoFor ?: return
        if (!isoLifecycle.isOpening(generation)) return
        val clk = checkNotNull(clock)
        val track = clk.Track()
        val domain = checkNotNull(video).domain
        // One stamp track per encoder: the ISO's frames are stamped on the session clock like live's, so the file and
        // the live picture share one time base.
        val stamp: (Long) -> Long? = { ns -> track.stamp(clk.toUs(ns, domain)) }
        try {
            factory.open(microphone, isoCfg, stamp, { take ->
                val posted = h.post {
                    val accepted = take?.let { running && isoLifecycle.accepted(generation) } == true
                    if (accepted) {
                        val opened = checkNotNull(take)
                        h.removeCallbacks(watchIsoRunnable)
                        growth = IsoGrowth(nowMs(), recovering = IsoStall.of(isoProblem))
                        iso = opened; isoGeneration = generation
                        h.postDelayed(watchIsoRunnable, 1_000)
                        isoRestart.started(nowMs())
                        opened.onFault = { h.post { isoFaulted(opened, microphone) } }
                        isoThen?.also { isoThen = null }?.invoke()
                    } else take?.let { t -> Thread { t.close(IsoClipStore.Status.INTERRUPTED) }.start() }
                    onChanged()
                }
                if (!posted) take?.let { t -> Thread { t.close(IsoClipStore.Status.INTERRUPTED) }.start() }
            }) { why ->
                h.post {
                    if (isoLifecycle.failed(generation)) {
                        isoProblem = why
                        failure = why
                        if (!running) return@post
                        isoWantedIntent = null
                        isoOpenFailed = null
                        isoThen?.also { isoThen = null }?.invoke()
                        onIsoStartFailed?.invoke(why)
                        onChanged()
                    }
                }
            }
        } catch (e: Exception) {
            if (isoLifecycle.failed(generation)) {
                isoProblem = e.message ?: "ISO could not start"
                failure = isoProblem
                if (!running) return
                isoWantedIntent = null
                isoThen = null
                isoOpenFailed = null
                onIsoStartFailed?.invoke(checkNotNull(isoProblem))
                onChanged()
            }
        }
    }

    /**
     * The ISO recorder faulted (fault boundary): only the ISO restarts. The faulted take is closed as interrupted (what
     * reached the disk is kept) and a new take opens on the running camera; live and the mic are untouched.
     */
    private fun isoFaulted(take: IsoTake, microphone: Boolean) {
        if (iso !== take || !running || isoGeneration?.let(isoLifecycle::acceptedCurrent) != true) return
        h.removeCallbacks(watchIsoRunnable)
        iso = null; growth = null
        isoGeneration = null
        // A fault can beat every watchdog tick. Alert once across retries, until a replacement writes to disk.
        // It also takes over from a camera stall.
        if (isoProblem != IsoStall.STORAGE.problem) {
            isoProblem = IsoStall.STORAGE.problem
            onIsoStalled?.invoke(IsoStall.STORAGE)
        }
        android.util.Log.w("LiveRig", "iso take faulted; opening a new take")
        val complete = closingTakes.begin()
        Thread({ take.closeAfterFault(complete) }, "rig-iso-close").start()
        val generation = isoLifecycle.restart()
        isoRestartPending?.let(h::removeCallbacks)
        isoFaultRetry.schedule(generation, microphone)
        val retry = Runnable { retryIsoAfterFault() }
        isoRestartPending = retry
        h.postDelayed(retry, isoRestart.failed(nowMs()))
        onChanged()
    }
    private val isoRestart = PartRestarter()
    private var isoRestartPending: Runnable? = null

    private fun retryIsoAfterFault() {
        if (!cameraOn) return // Keep the same posted Runnable reference for cancellation and camera-start replay.
        val retry = isoFaultRetry.takeIfReady(cameraOn) {
            running && iso == null && isoLifecycle.isCurrent(it)
        } ?: return
        isoRestartPending = null
        val (generation, microphone) = retry
        isoOpenFailed = { why -> onIsoStartFailed?.invoke(why) }
        startIso(microphone, generation)
    }

    override fun cue(cue: LiveCue) { onChanged() }

    override fun networkChanged() { publisher?.networkChanged(); returnLeg?.networkChanged() }

    /** Android reports no default network: the live leg is down at once (the ISO, if any, continues). */
    override fun networkLost() { publisher?.networkLost() }

    override fun trimMemory() {}

    /**
     * Heat, battery, a busy encoder: the live encoder for the new step (lead, #1070 rule 4). The camera keeps running
     * and the ISO never notices.
     * - Same size (LOWER_BITRATE, and back): the bitrate changes in place; no new encoder.
     * - Another size: make before break. The new encoder is fed beside the working one and takes over at its first
     *   usable keyframe ([swap], cut by media time). The working encoder is never stopped before that: a new one that
     *   throws, fails or gives no key in [HANDOVER_MAX_MS] is released, the working one keeps the wire at the bitrate
     *   of the step, and the step is tried again after 10, 30, then 60 s ([StepRetry]). A wrong size is not an outage.
     * - A codec that reports fewer than two instances: break then make. If the new one then cannot be made, the old
     *   size is started again at once.
     * Without an ISO the camera stays at the full live size and a smaller encoder takes scaled frames. AUDIO_ONLY
     * stops live video; leaving it starts it.
     */
    fun deviceStep(s: DeviceStep) = h.post {
        if (s == step) return@post
        step = s
        cancelStepRetry()
        applyStep()
        onChanged()
    }.let {}

    private val stepRetry = StepRetry()
    private var retryPending: Runnable? = null

    /** A new step, a camera switch or the end of live: a pending size-step retry is dropped and its ladder reset. */
    private fun cancelStepRetry() {
        retryPending?.let { h.removeCallbacks(it) }; retryPending = null
        stepRetry.succeeded()
    }

    /** Rig thread: bring the live encoder to [step]'s config. */
    private fun applyStep() {
        val cur = venc
        val c = configFor(step)
        when {
            !liveVideoWanted() -> { swap.set(null); if (!cameraRequiredForIso(iso != null, isoLifecycle.wanted)) stopCamera() }
            cur == null || !cameraOn -> startVideo()
            cur.cfg.width == c.width && cur.cfg.height == c.height && cur.cfg.fps == c.fps -> {
                cur.setBitrate(c.bitrateBps)
                android.util.Log.i("LiveRig", "step ${step} bitrate ${c.bitrateBps} in place")
            }
            encoderInstances(c) < 2 -> breakThenMake(cur.cfg, c)
            else -> handOver(cur, c)
        }
    }

    private fun handOver(cur: LiveVideoEncoder, c: LiveVideoConfig) {
        if (swap.next != null) return // one hand-off at a time; the step is read again when it ends
        val second = runCatching { newEncoder(c) }.getOrNull()
        if (second == null) { stepFailed(cur, c, "the new encoder could not be made"); return }
        swap.begin(second)
        // The working encoder keeps the wire until the new one's first keyframe: ask for it now, bound the overlap.
        // Asked again every KEY_ASK_MS while none is usable: a request made before the encoder had its first input
        // can be lost, and the interval key may be a second away (run 51983225529: 2 of 3 grow-backs gave none in 2 s).
        second.requestKeyframe()
        val ask = object : Runnable {
            override fun run() {
                if (!swap.mayAskKey(second)) return
                second.requestKeyframe(); h.postDelayed(this, KEY_ASK_MS)
            }
        }
        h.postDelayed(ask, KEY_ASK_MS)
        h.postDelayed({
            if (swap.next !== second) return@postDelayed
            val st = swap.nextStats()
            if (!swap.settle()) swap.current?.let { stepFailed(it, c, "no keyframe in $HANDOVER_MAX_MS ms: " +
                "units=${st.units} keys=${st.keys} covered=${st.covered} first_unit_ms=${st.firstUnitMs ?: -1} fed=${second.offered} " +
                "busy=${second.droppedBusy}") }
        }, HANDOVER_MAX_MS)
    }

    /** A hand-off ended (on the encoder thread): a step that changed meanwhile is applied now. */
    private fun handedOver() = h.post {
        if (!running) return@post
        stepRetry.succeeded()
        val cur = venc ?: return@post
        finishHandover(cur.cfg, configFor(step), { cur.setBitrate(it) }, ::applyStep)
    }.let {}

    /** The working encoder stays; its bitrate follows the step; the step is tried again later. */
    private fun stepFailed(cur: LiveVideoEncoder, c: LiveVideoConfig, why: String) {
        cur.setBitrate(minOf(c.bitrateBps, cur.cfg.bitrateBps))
        val wait = stepRetry.failed()
        android.util.Log.w("LiveRig", "size step to ${c.width}x${c.height} failed ($why); kept ${cur.cfg.width}x${cur.cfg.height}, retry in ${wait / 1000} s")
        // The retry re-reads the step when it runs (never the config it failed with), and only ever moves to that
        // step's size: when conditions improved meanwhile, deviceStep cancelled it and applied the new step.
        val r = Runnable { retryPending = null; if (running && liveVideoWanted()) applyStep() }
        retryPending = r
        h.postDelayed(r, wait)
    }

    /** One codec instance only: the old encoder goes first; if the new one cannot be made, the old size comes back. */
    private fun breakThenMake(old: LiveVideoConfig, c: LiveVideoConfig) {
        android.util.Log.i("LiveRig", "size step to ${c.width}x${c.height} break then make (one encoder instance)")
        swap.set(null)
        val made = runCatching { newEncoder(c) }.getOrNull()
            ?: runCatching { newEncoder(old) }.getOrNull().also {
                android.util.Log.w("LiveRig", "size step to ${c.width}x${c.height} failed; back to ${old.width}x${old.height}")
            }
        if (made == null) { h.postDelayed(::startVideo, vRestart.failed(nowMs())); return }
        swap.set(made)
        made.requestKeyframe()
    }

    private fun configFor(s: DeviceStep): LiveVideoConfig = supervisedConfig(deviceConfig(cfg, s))

    /** The device step and the supervisor's step: the smaller of the two wins; the frame rate is never lowered. */
    private fun supervisedConfig(c: LiveVideoConfig): LiveVideoConfig {
        val v = encoding?.video ?: return c
        // A rate the studio named as too high (never below the programme's: the supervisor's rule, #1156).
        if (v.fps < c.fps) return supervisedSize(c.copy(fps = v.fps), v)
        return supervisedSize(c, v)
    }

    private fun supervisedSize(c: LiveVideoConfig, v: VideoStep): LiveVideoConfig {
        if (v.width >= c.width) return c
        val scale = v.width.toDouble() / cfg.width
        return c.copy(width = v.width, height = v.height, bitrateBps = maxOf(150_000, (cfg.bitrateBps * scale * scale).toInt()))
    }

    internal companion object {
        /** The pending encoder missed in-place updates to the old one. Replay the latest rate, not its startup rate. */
        fun finishHandover(current: LiveVideoConfig, target: LiveVideoConfig, setBitrate: (Int) -> Unit, reapply: () -> Unit) {
            if (current.width != target.width || current.height != target.height || current.fps != target.fps) reapply()
            else setBitrate(target.bitrateBps)
        }

        /** The smallest picture any step sends: 320x180 (or 180x320 held upright), at the full rate. */
        const val LOWEST_SHORT = 180
        /** A size step's overlap: the new encoder's first keyframe is due within one GOP (1 s) at most. */
        const val HANDOVER_MAX_MS = 2_000L
        /** While a hand-off has no usable keyframe, the new encoder is asked again this often. */
        const val KEY_ASK_MS = 500L

        /**
         * Pure: the live config for a device step (owner rule, #1156: the frame rate is always [cfg]'s). Bitrate first,
         * then half size, then the lowest size; AUDIO_ONLY sends no video (the encoder is not started) and keeps the
         * lowest config for when video comes back.
         */
        fun deviceConfig(cfg: LiveVideoConfig, s: DeviceStep): LiveVideoConfig = when (s) {
            DeviceStep.FULL -> cfg
            DeviceStep.LOWER_BITRATE -> cfg.copy(bitrateBps = cfg.bitrateBps / 2)
            DeviceStep.LOWER_RESOLUTION -> scaled(cfg, 2)
            DeviceStep.LOWEST_RESOLUTION, DeviceStep.AUDIO_ONLY -> lowest(cfg)
        }

        /** Best first, all at [cfg]'s rate: full, two thirds, half, lowest (duplicates dropped). */
        fun stepLadder(cfg: LiveVideoConfig): List<LiveVideoConfig> =
            listOf(cfg, scaled(cfg, 3, 2), scaled(cfg, 2), lowest(cfg)).distinctBy { it.width to it.height }

        private fun scaled(cfg: LiveVideoConfig, div: Int, mul: Int = 1): LiveVideoConfig {
            val w = even(cfg.width * mul / div); val h = even(cfg.height * mul / div)
            val l = lowest(cfg)
            if (w <= l.width || h <= l.height) return l
            val scale = w.toDouble() / cfg.width
            return cfg.copy(width = w, height = h, bitrateBps = maxOf(150_000, (cfg.bitrateBps * scale * scale).toInt()))
        }

        private fun lowest(cfg: LiveVideoConfig): LiveVideoConfig {
            val portrait = cfg.height > cfg.width
            val short = minOf(LOWEST_SHORT, minOf(cfg.width, cfg.height))
            val long = minOf(maxOf(cfg.width, cfg.height), even(short * 16 / 9))
            val (w, h) = if (portrait) short to long else long to short
            if (w == cfg.width && h == cfg.height) return cfg
            val scale = w.toDouble() * h / (cfg.width.toDouble() * cfg.height)
            return cfg.copy(width = maxOf(160, w), height = maxOf(120, h), bitrateBps = maxOf(150_000, (cfg.bitrateBps * scale).toInt()))
        }

        private fun even(v: Int) = v - v % 2
    }

    /**
     * Live only: the publisher, the live encoders and the return stop. With the ISO recording, the camera and mic
     * keep feeding it (rule: held states and a live stop end only live sending; the ISO continues).
     */
    override fun stopLive() = h.post {
        lastIntent = null
        notices = emptySet()
        cancelStepRetry()
        stopPublisher()
        returnLeg?.stop(); returnLeg = null
        swap.set(null)
        if (!isoLifecycle.wanted) stopAll() else {
            aenc?.release(); aenc = null
        }
        onChanged()
    }.let {}

    private fun stopAll() {
        running = false
        lastIntent = null
        isoWantedIntent = null
        isoThen = null
        isoOpenFailed = null
        isoLifecycle.stop()
        isoGeneration = null
        isoRestartPending?.let(h::removeCallbacks); isoRestartPending = null
        isoFaultRetry.cancel()
        h.removeCallbacks(watchIsoRunnable)
        stopCamera()
        runCatching { audio?.stop() }; aenc?.release(); aenc = null
    }

    /** Closes the ISO file (moov written) and publishes it; live, if still sending, is untouched. */
    override fun stopIso() = stopIso {}

    fun stopIso(saved: () -> Unit) {
        if (!h.post {
        // Failure also emits StopIso to reconcile the controller; keep its reason once the rig has stopped the take.
        if (isoLifecycle.wanted) isoProblem = null
            stopIsoForTake(iso, IsoClipStore.Status.COMPLETE, saved)
        }) saved()
    }

    override fun release() {
        // A release while recording (the service is going away) closes the file as interrupted, never abandoned open.
        h.post {
            val take = iso
            iso = null
            isoWantedIntent = null
            isoThen = null
            isoOpenFailed = null
            isoLifecycle.stop()
            isoGeneration = null
            isoRestartPending?.let(h::removeCallbacks); isoRestartPending = null
            isoFaultRetry.cancel()
            h.removeCallbacks(watchIsoRunnable)
            take?.let { Thread({ it.close(IsoClipStore.Status.INTERRUPTED) }, "rig-iso-close").start() }
            stopPublisher()
            returnLeg?.stop(); returnLeg = null
            swap.set(null)
            stopAll()
            thread.quitSafely()
        }
    }
}

/** How the publisher packages video ([format]) and where the AVC1 avcC comes from ([videoConfig]). */
internal class PublishSpec(val format: studio.conspect.cast.tv.live.session.VideoFormat,
    val videoConfig: () -> ByteArray?, val currentSize: () -> Pair<Int, Int>?)

/** A source failure as the person reads it (lead, design gate 2: a start that fails says what failed). Pure. */
internal object SourceFailure {
    fun camera(e: Exception): String = when {
        e is SecurityException -> "Camera permission off"
        e.message == "camera busy" -> "Camera in use by the ISO recording"
        e.message?.startsWith("camera error 1") == true || e.message?.startsWith("camera error 2") == true -> "Camera in use by another app"
        e.message?.startsWith("camera error 3") == true -> "Camera turned off by a device policy"
        e.message == "disconnected" -> "Camera taken by another app"
        else -> "Camera could not start"
    }
    fun mic(e: Exception): String = when {
        e is SecurityException -> "Microphone permission off"
        e.message == "mic busy" -> "Microphone in use by the ISO recording"
        else -> "Microphone could not start"
    }
}

/** What each medium really sends (lead, run 51890651300). Pure. */
internal object MediaFlow {
    const val STALE_MS = 2_000L
    data class Stopped(val camera: String?, val mic: String?)

    fun confirmedReason(requested: Boolean, enabled: Boolean, receiving: Boolean, lastMs: Long?,
        nowMs: Long, why: String): String? = when {
        !requested -> null
        !enabled -> "not enabled for this live stream"
        lastMs == null -> why
        else -> reason(true, lastMs, nowMs, why) ?: if (receiving) null else "not confirmed by the studio"
    }
    /** Null while [wanted] media flows (or before its first unit); else [why]. */
    fun reason(wanted: Boolean, lastMs: Long?, nowMs: Long, why: String): String? =
        if (!wanted || lastMs == null || nowMs - lastMs <= STALE_MS) null else why
}
