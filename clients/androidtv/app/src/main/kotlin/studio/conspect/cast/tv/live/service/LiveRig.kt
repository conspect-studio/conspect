package studio.conspect.cast.tv.live.service

import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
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
    /** This source can write into a Surface ([startToSurface]); a pattern cannot, and the rig keeps YUV for it. */
    val surfaceCapable: Boolean get() = false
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
    fun networkChanged() {}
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
    /**
     * glPath (lead, on 4e4a68f1): the GL fan-out for the camera, or null (the default) for the YUV path. Only the lab
     * passes one until the GL path has passed the emulator legs.
     */
    glFans: studio.conspect.cast.tv.live.media.GlFanFactory<android.view.Surface>? = null,
    /** MemoryInfo for the GL pools' budget (null: in doubt). */
    glMemory: () -> studio.conspect.cast.tv.live.media.GlPlan.Memory? = { null },
) : MediaRig {
    /** Opens the store reservation and the recorder for one take; [IsoTake.close] publishes it. */
    internal fun interface IsoTakeFactory {
        /** Called on the rig thread; [ready] gets the take (or null, with the reason in [failed]) on any thread. */
        fun open(microphone: Boolean, cfg: LiveVideoConfig, stamp: (Long) -> Long?, ready: (IsoTake?) -> Unit, failed: (String) -> Unit,
                 surfaceInput: Boolean)
    }
    internal interface IsoTake {
        /** GL path: the ISO encoder's input Surface, drawn by the fan-out (null: YUV frames through [frame]). */
        val inputSurface: android.view.Surface? get() = null
        fun frame(image: android.media.Image)
        fun frameFilled(ns: Long, fill: (Array<android.media.Image.Plane>) -> Unit)
        fun pcm(block: ShortArray, us: Long)
        /** Blocking: closes the file and publishes it. Called off the rig thread. */
        fun close(clean: Boolean)
        val framesDropped: Long
        val bytes: Long
        /** The take's size on disk now (what [isoRecording] is judged by, with [written]). */
        val fileBytes: Long get() = bytes
        /** Samples the file thread has taken into the take (progress between fragments). */
        val written: Long get() = fileBytes
        /** Sound was lost from the take (a mic block dropped): shown at once, and the take is published incomplete. */
        val soundLost: Boolean get() = false
        /** Frames offered by the camera, frames the ISO encoder refused (no free input), samples written (item 8). */
        val stats: String get() = ""
        /** Set by the rig: the recorder faulted (any thread). The rig closes this take and opens a new one. */
        var onFault: (() -> Unit)?
            get() = null
            set(@Suppress("UNUSED_PARAMETER") v) {}
    }
    @Volatile private var iso: IsoTake? = null
    /** The ISO is recording now (REC on the screen). */
    val isoRecording: Boolean get() = iso != null && growth?.stalled != true
    private var growth: IsoGrowth? = null
    /** Called on the rig thread once when the ISO stops growing on disk; the service alerts audibly. */
    @Volatile var onIsoStalled: (() -> Unit)? = null
    private fun watchIso() {
        val take = iso ?: return
        val g = growth ?: return
        if (g.sample(nowMs(), take.fileBytes, take.written)) {
            isoProblem = "The ISO is not writing to storage"
            android.util.Log.w("LiveRig", "iso stalled bytes=${take.fileBytes} written=${take.written} ${take.stats}")
            onIsoStalled?.invoke(); onChanged()
        } else if (!g.stalled && isoProblem == "The ISO is not writing to storage") { isoProblem = null; onChanged() }
        // Every 5 s: the take's counters, for the emulator rounds that have no instrumentation (iso-kill, headroom).
        // GL: the take's counters include the fan's (ISO stream drops, ingest skips; repeats and superseded of live).
        if (++isoTicks % 5 == 0) android.util.Log.i("LiveRig", "iso stats ${take.stats}" +
            (gl?.takeIf { it.fan != null }?.let { g -> " gl ${g.stats { e -> e.stalls.worstMs() }}" } ?: ""))
        if (take.soundLost && isoProblem == null) {
            isoProblem = "ISO sound has gaps · the take is kept, marked incomplete"
            android.util.Log.w("LiveRig", "iso sound lost ${take.stats}")
            onChanged()
        }
        h.postDelayed(::watchIso, 1_000)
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
    private var lastIntent: LiveIntent? = null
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
    /** Off unless [glFans] was given; also off after its EGL setup failed or for a source without a Surface mode. */
    private val gl = glFans?.let { f ->
        val releaser = java.util.concurrent.Executors.newSingleThreadExecutor { r -> Thread(r, "rig-gl-release") }
        studio.conspect.cast.tv.live.media.GlRigPath<LiveVideoEncoder, android.view.Surface>(f, releaser, { it.release() }, glMemory) { line ->
            android.util.Log.i("LiveRig", line)
        }
    }
    /** The GL path is used for this video: asked for, usable, and the source can write into a Surface. */
    private val glOn: Boolean get() = gl?.usable == true && video?.surfaceCapable == true
    private val swap = studio.conspect.cast.tv.live.media.EncoderSwap<LiveVideoEncoder>(
        // GL: the encoder's stream ends first (its EGL surface goes on its own thread), then the codec.
        release = { e -> gl?.releaseEncoder(e) ?: e.release() }, requestKey = { it.requestKeyframe() }, nowMs = { nowMs() },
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
            // GL: the fan (with the ISO's pool) first, so a failed EGL setup opens the take in YUV mode, never a
            // surface-mode take with nothing drawing into it.
            if (glOn) startGl(isoPlanned = true)
            startIso(intent.mic && audio != null) { startVideo() }
        }
        else if (wantVideo) startVideo()
        if (wantAudio) startAudio()
        if (intent.returnOn) startReturn()
    }.let {}

    private fun startReturn() {
        if (returnLeg != null) return
        returnLeg = returnFor?.invoke(onChanged)?.also { it.start() }
    }

    /** The person turned the return on or off while live; sending is untouched either way. */
    fun returnOn(on: Boolean) = h.post {
        if (!running) return@post
        if (on) startReturn() else { returnLeg?.stop(); returnLeg = null }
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
        val spec = PublishSpec(encoding?.format ?: studio.conspect.cast.tv.live.session.VideoFormat.AVC3) { venc?.avcC }
        publisher = publisherFor(wantVideo, wantAudio, { aenc?.asc }, { venc?.requestKeyframe() }, { v ->
            val was = view
            view = v
            h.post { legChanged(v.leg) }
            if (was?.sending != v.sending || was?.otherDevice != v.otherDevice) onChanged()
        }, spec).also { it.rotate(sentRotation); it.start() }
    }

    /** Rig thread. The publish leg's state into the supervisor; its effects back onto the rig. */
    /** Interactive sign-in finished: the supervisor renews the held session and resumes (same destination). */
    fun signedIn() = h.post { if (running) apply(supervisor.on(SupEvent.SignedIn(nowMs()))) }.let {}

        private fun legChanged(leg: LegState) {
        if (!running) return
        val fx = when (leg) {
            is LegState.Held -> supervisor.on(SupEvent.LegHeld(LegId.PUBLISH, leg.failure, leg.kind, nowMs()))
            is LegState.Live -> supervisor.on(SupEvent.LegLive(LegId.PUBLISH, nowMs()))
            else -> emptyList()
        }
        apply(fx)
    }

    private fun apply(fx: List<SupEffect>) {
        for (e in fx) when (e) {
            SupEffect.RenewSession -> renewSession?.invoke { outcome, person ->
                h.post { if (running) apply(supervisor.on(SupEvent.Renewed(outcome, nowMs(), person))) }
            } ?: h.postDelayed({ if (running) apply(supervisor.on(SupEvent.Renewed(RenewOutcome.BACKEND_UNREACHABLE, nowMs()))) }, 0)
            is SupEffect.Reconfigure -> reconfigure(e.encoding)
            is SupEffect.Resume -> if (e.leg == LegId.PUBLISH) publisher?.resume()
            is SupEffect.ScheduleTick -> h.postDelayed({ if (running) apply(supervisor.on(SupEvent.Tick(nowMs()))) },
                maxOf(0L, e.atMs - nowMs()))
        }
        val n = supervisor.notices
        if (n != notices) { notices = n; onChanged() }
    }

    /**
     * An encoding step from the supervisor: make before break. The new publisher (and video encoder) starts while the
     * old one still sends whatever it can, then the old one stops.
     */
    private fun reconfigure(e: Encoding) {
        encoding = e
        val intent = lastIntent ?: return
        val old = publisher
        val wantVideo = intent.camera && video != null && e.video != null
        val wantAudio = intent.mic && audio != null && e.audio
        stopVideo()
        startPublisher(wantVideo, wantAudio)
        if (wantVideo) startVideo()
        old?.stop()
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
            iso?.frameFilled(timestampNs, fill)
            var took = false
            for (e in swap.targets()) took = e.offerFilled(timestampNs, active, waitMs, fill) or took
            return took
        }
    }

    /** GL ingest thread: the camera's frame went into the fan-out (the rate line and a switch's end count it). */
    private fun glFrameArrived(ns: Long) { video?.glFrame(ns); frameArrived() }

    /** Camera thread: the first frame after a switch opened a camera ends the switch on the rig thread. */
    private fun frameArrived() {
        if (!awaitingFrame) return
        awaitingFrame = false
        h.post { if (running) switcher.frame(nowMs())?.let(::switchEnded) }
    }

    private fun liveVideoWanted() = running && video != null && step != DeviceStep.AUDIO_ONLY &&
        encoding?.let { it.video == null } != true && lastIntent?.camera == true

    private fun startVideo() {
        if (!running || video == null) return
        // GL: the pools are allocated before the first frame (with the ISO's when the take is open now).
        val fan = if (glOn && (liveVideoWanted() || iso != null)) startGl(isoPlanned = iso != null) else null
        if (liveVideoWanted()) {
            if (venc == null) newEncoderOrNull(configFor(step))?.let { swap.set(it) }
        }
        if ((venc != null || iso != null) && !cameraOn) {
            cameraOn = true
            // Without an ISO the camera runs at the full live size: a device step then changes only the encoder
            // (make before break, no camera restart); a smaller encoder takes scaled frames.
            val camCfg = if (iso != null) isoCfg else configFor(DeviceStep.FULL)
            val failed: (Exception) -> Unit = { e -> h.post { videoFailed(e) } }
            val surface = fan?.cameraSurface
            if (surface == null || !video.startToSurface(surface, camCfg, { w, hh -> fan.cameraSize(w, hh) }, failed))
                video.start(fanOut, camCfg, failed)
            vRestart.started(nowMs())
        }
    }

    /** GL: the fan for this video (pools first), its ISO stream when a take is open; null keeps the YUV path. */
    private fun startGl(isoPlanned: Boolean): studio.conspect.cast.tv.live.media.GlFan<android.view.Surface>? {
        val g = gl ?: return null
        val had = g.fan
        val live = configFor(DeviceStep.FULL)
        val take = iso
        val isoAt = if (isoPlanned) Triple(isoCfg.width, isoCfg.height, isoCfg.fps) else null
        val fan = g.start(Triple(live.width, live.height, live.fps), isoAt) { ns ->
            glFrameArrived(ns)
        } ?: return null
        if (had == null) {
            LivePreview.listen(glPreview); glPreview()
            h.postDelayed(::logGl, GL_STATS_MS)
            // A surface-mode take already open (the fan had gone and comes back): its stream now.
            take?.takeIf { it.inputSurface != null }?.let(::attachIsoGl)
        }
        return fan
    }

    /** The preview is the fan's stream: it comes and goes with the screen's surface; ingest and encoders go on. */
    private val glPreview: () -> Unit = { val s = LivePreview.surface?.takeIf { it.isValid }; glRelease.execute { gl?.preview(s) } }
    private val glRelease = java.util.concurrent.Executors.newSingleThreadExecutor { r -> Thread(r, "rig-gl-preview") }

    /** GL: the ISO's stream (unpaced: each frame at its own sensor time, so the file has the real timestamps). */
    private fun attachIsoGl(take: IsoTake) {
        val s = take.inputSurface ?: return
        gl?.attachIso(s, Triple(isoCfg.width, isoCfg.height, isoCfg.fps)) { ok ->
            if (!ok) h.post { if (iso === take) { isoProblem = "ISO could not start"; onChanged() } }
        }
    }

    /** Every [GL_STATS_MS] while the GL path runs: shown, repeats, superseded, queue drops and stall per stream. */
    private fun logGl() {
        val g = gl ?: return
        if (g.fan == null) return
        android.util.Log.i("LiveRig", "gl stats ${g.stats { it.stalls.worstMs() }}")
        h.postDelayed(::logGl, GL_STATS_MS)
    }

    /** GL: the fan goes when no video is left (no live encoder, no ISO). */
    private fun stopGl() {
        val g = gl ?: return
        if (g.fan == null) return
        LivePreview.unlisten(glPreview)
        g.release()
    }

    /** Closing blocks for the encoders to drain: off the rig thread. GL: the ISO's stream ends before its input does. */
    private fun closeIso(take: IsoTake, clean: Boolean, then: () -> Unit = {}) {
        // The fan as it is now, on the rig thread: a stopGl right after must not let the close skip the detach.
        val fan = gl?.fan
        Thread({
            if (take.inputSurface != null) gl?.detachIso(fan)
            take.close(clean); then()
        }, "rig-iso-close").start()
    }

    /**
     * One live video encoder at [c]. Its units go out through [swap] (only the encoder in use reaches the wire). A
     * failure of the one being handed over to drops it; the one in use is rebuilt.
     */
    /** [newEncoder], or null after its failure was handled (logged; the restart backoff runs). */
    private fun newEncoderOrNull(c: LiveVideoConfig): LiveVideoEncoder? = runCatching { newEncoder(c) }.getOrElse { e ->
        android.util.Log.w("LiveRig", "video encoder could not be made: ${e.javaClass.simpleName}")
        h.postDelayed(::startVideo, vRestart.failed(nowMs())); null
    }

    private fun newEncoder(c: LiveVideoConfig): LiveVideoEncoder {
        val glNow = gl?.fan != null && glOn
        val clk = checkNotNull(clock)
        val track = clk.Track() // each encoder drains on its own thread: one track per encoder instance
        val v = checkNotNull(video)
        var self: LiveVideoEncoder? = null
        // The clock of the camera in use, read per frame: a switch may bring a camera with another clock.
        return LiveVideoEncoder(c, { ns -> track.stamp(clk.toUs(ns, v.domain)) }, { u: EncodedUnit ->
            val e = self ?: return@LiveVideoEncoder
            swap.output(e, u.ptsUs, u.key) {
                publisher?.video(u); lastVideoMs = nowMs()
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
        } }, surfaceInput = glNow)
            .also { self = it }
            .also { e ->
                // GL: a paced stream at the encoder's rate draws into its input Surface.
                if (glNow && gl?.attachEncoder(e, e.inputSurface, c.width, c.height, c.fps) != true) {
                    e.release(); throw IllegalStateException("gl stream")
                }
            }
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
        // Only what should go out now: a heat step to audio only, or a supervisor step without video, is no stop.
        val camera = MediaFlow.reason(liveVideoWanted(), lastVideoMs, now,
            failure?.takeIf { it.startsWith("Camera") } ?: "no picture from the camera")
        val mic = MediaFlow.reason(running && i.mic && audio != null && encoding?.audio != false, lastAudioMs, now,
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
        h.postDelayed(::startVideo, vRestart.failed(nowMs()))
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
                iso = null; growth = null
                closeIso(t, clean = true)
                startIso(lastIntent?.mic == true) {}
            }
        }
        android.util.Log.i("LiveRig", "lab restart $part")
    }

    /** The camera in use (null without one) and whether a switch is possible now (two cameras, no ISO take). */
    val cameraId: String? get() = video?.cameraId
    val canSwitch: Boolean get() = video != null && CameraChoice.switchable(video.cameras) && iso == null && !switcher.busy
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
     * ISO take records: its file has one orientation and size (the button says so). Rig thread.
     */
    fun switchCamera() = h.post {
        val v = video ?: return@post
        if (!running || iso != null) return@post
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
        if (iso == null) stopCamera()
        swap.set(null)
        if (iso == null) stopGl()
    }

    private fun stopCamera() {
        if (cameraOn) runCatching { video?.stop() }
        cameraOn = false
    }

    private fun startAudio() {
        if (!running || audio == null) return
        val clk = checkNotNull(clock)
        aenc = audioEncoder(clk)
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

    private fun audioEncoder(clk: PublishClock) = LiveAudioEncoder(64_000, { u ->
        publisher?.audio(u); lastAudioMs = nowMs()
        val lag = (clk.toUs(System.nanoTime(), PublishClock.Domain.MONOTONIC) - u.ptsUs) / 1000
        audioLagMs.accumulateAndGet(lag, ::maxOf)
    }, {}) { e -> h.post { audioEncoderFailed(e) } }

    /** The live audio encoder failed: only it is rebuilt; the mic (and the ISO's sound) keeps running. */
    private fun audioEncoderFailed(e: Exception) {
        android.util.Log.w("LiveRig", "audio encoder failed: ${e.javaClass.simpleName}")
        aenc?.release(); aenc = null
        h.postDelayed({
            val clk = clock
            if (running && aenc == null && clk != null && lastIntent?.mic == true && publisher != null) aenc = audioEncoder(clk)
        }, aRestart.failed(nowMs()))
    }

    private fun audioFailed(e: Exception) {
        if (failure == null) failure = SourceFailure.mic(e)
        runCatching { audio?.stop() }
        aenc?.release(); aenc = null
        h.postDelayed(::startAudio, aRestart.failed(nowMs()))
    }

    /** Muted or in a call: silence keeps the audio track continuous, so nothing re-negotiates when it comes back. */
    override fun micLive(on: Boolean) { micGate = on }

    /** In a call the ISO records silence too (the person's call is not theirs to record). */
    @Volatile private var inCallForIso = false
    override fun callActive(on: Boolean) { inCallForIso = on }

    /** Rig thread. Reserve, open, then [then] (the camera starts at the ISO size once the take is ready). */
    private fun startIso(microphone: Boolean, then: () -> Unit) {
        val factory = isoFor ?: return then()
        val clk = checkNotNull(clock)
        val track = clk.Track()
        val domain = checkNotNull(video).domain
        // One stamp track per encoder: the ISO's frames are stamped on the session clock like live's, so the file and
        // the live picture share one time base.
        val stamp: (Long) -> Long? = { ns -> track.stamp(clk.toUs(ns, domain)) }
        factory.open(microphone, isoCfg, stamp, { take ->
            h.post {
                if (take != null && running) {
                    iso = take; isoProblem = null; growth = IsoGrowth(nowMs()); h.postDelayed(::watchIso, 1_000)
                    take.onFault = { h.post { isoFaulted(take, microphone) } }
                    // GL with the fan running: the start pool when the take was planned with it, else (a new take
                    // during live) its own pool, allocated off ingest.
                    if (take.inputSurface != null && gl?.fan != null) attachIsoGl(take)
                }
                else take?.let { t -> closeIso(t, clean = false) }
                then(); onChanged()
            }
        }, { why -> h.post { isoProblem = why; then(); onChanged() } }, surfaceInput = glOn)
    }

    /**
     * The ISO recorder faulted (fault boundary): only the ISO restarts. The faulted take is closed as interrupted (what
     * reached the disk is kept) and a new take opens on the running camera; live and the mic are untouched.
     */
    private fun isoFaulted(take: IsoTake, microphone: Boolean) {
        if (iso !== take || !running) return
        iso = null; growth = null
        android.util.Log.w("LiveRig", "iso take faulted; opening a new take")
        closeIso(take, clean = false)
        h.postDelayed({ if (running && iso == null && cameraOn) startIso(microphone) {} }, isoRestart.failed(nowMs()))
        onChanged()
    }
    private val isoRestart = PartRestarter()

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
            !liveVideoWanted() -> { swap.set(null); if (iso == null) stopCamera() }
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
        val c = configFor(step)
        val cur = venc ?: return@post
        if (cur.cfg.width != c.width || cur.cfg.height != c.height) applyStep()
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
        /** The smallest picture any step sends: 320x180 (or 180x320 held upright), at the full rate. */
        const val LOWEST_SHORT = 180
        /** A size step's overlap: the new encoder's first keyframe is due within one GOP (1 s) at most. */
        const val HANDOVER_MAX_MS = 2_000L
        /** While a hand-off has no usable keyframe, the new encoder is asked again this often. */
        const val KEY_ASK_MS = 500L
        /** The GL path's counters line. */
        const val GL_STATS_MS = 5_000L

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
        cancelStepRetry()
        publisher?.stop(); publisher = null
        returnLeg?.stop(); returnLeg = null
        swap.set(null)
        view = null
        if (iso == null) stopAll() else { lastIntent = lastIntent?.copy(camera = false, mic = false); aenc?.release(); aenc = null }
    }.let {}

    private fun stopAll() {
        running = false
        h.removeCallbacksAndMessages(null)
        stopCamera()
        swap.set(null)
        stopGl()
        runCatching { audio?.stop() }; aenc?.release(); aenc = null
    }

    /** Closes the ISO file (moov written) and publishes it; live, if still sending, is untouched. */
    override fun stopIso() = h.post {
        val take = iso ?: return@post
        iso = null
        // Closing blocks for the encoders to drain: never on the rig or camera thread.
        closeIso(take, clean = true) { h.post { onChanged() } }
        if (publisher == null) stopAll()
        else if (venc == null) { stopCamera(); stopGl() }
        else if (cameraOn) { stopCamera(); startVideo() } // back to the live size
        onChanged()
    }.let {}

    override fun release() {
        stopLive()
        // A release while recording (the service is going away) closes the file as interrupted, never abandoned open.
        h.post {
            iso?.let { t -> iso = null; if (t.inputSurface != null) gl?.detachIso(); t.close(clean = false) }
            stopAll(); thread.quitSafely()
        }
    }
}

/** How the publisher packages video ([format]) and where the AVC1 avcC comes from ([videoConfig]). */
internal class PublishSpec(val format: studio.conspect.cast.tv.live.session.VideoFormat, val videoConfig: () -> ByteArray?)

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
    /** Null while [wanted] media flows (or before its first unit); else [why]. */
    fun reason(wanted: Boolean, lastMs: Long?, nowMs: Long, why: String): String? =
        if (!wanted || lastMs == null || nowMs - lastMs <= STALE_MS) null else why
}
