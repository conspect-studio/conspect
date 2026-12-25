package studio.conspect.cast.tv.live.service

import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import studio.conspect.cast.tv.live.media.EncodedUnit
import studio.conspect.cast.tv.live.media.LiveAudioEncoder
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.media.LiveVideoEncoder
import studio.conspect.cast.tv.live.media.PublishClock
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.moq.PublishView

/** A picture source the rig drives (the camera adapter, or a synthetic pattern in tests). */
internal interface VideoSource {
    /** Clock of the frame timestamps (camera SENSOR_INFO_TIMESTAMP_SOURCE: REALTIME is BOOTTIME). */
    val domain: PublishClock.Domain
    /** Start delivering frames into [encoder]; [failed] restarts this source only. */
    fun start(encoder: LiveVideoEncoder, cfg: LiveVideoConfig, failed: (Exception) -> Unit)
    fun stop()
}

/** A sound source (the mic, or a tone in tests): 1024-sample 48 kHz mono blocks stamped in CLOCK_MONOTONIC ns. */
internal interface AudioSource {
    fun start(sink: (ShortArray, Long) -> Unit, failed: (Exception) -> Unit)
    fun stop()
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
        onView: (PublishView) -> Unit) -> MoqPublisher,
    private val onChanged: () -> Unit,
    private val nowMs: () -> Long = SystemClock::elapsedRealtime,
) : MediaRig {
    private val thread = HandlerThread("live-rig").apply { start() }
    private val h = Handler(thread.looper)
    private var publisher: MoqPublisher? = null
    private var venc: LiveVideoEncoder? = null
    private var aenc: LiveAudioEncoder? = null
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

    override fun start(intent: LiveIntent) = h.post {
        if (running) return@post
        running = true
        clock = PublishClock(System.nanoTime(), SystemClock.elapsedRealtimeNanos() - System.nanoTime())
        val wantVideo = intent.camera && video != null
        val wantAudio = intent.mic && audio != null
        publisher = publisherFor(wantVideo, wantAudio, { aenc?.asc }, { venc?.requestKeyframe() }) { v ->
            val was = view?.sending
            view = v
            if (was != v.sending) onChanged()
        }.also { it.start() }
        if (wantVideo) startVideo()
        if (wantAudio) startAudio()
    }.let {}

    private fun startVideo() {
        if (!running || video == null || step == DeviceStep.AUDIO_ONLY) return
        val c = configFor(step)
        val clk = checkNotNull(clock)
        val track = clk.Track() // each encoder drains on its own thread: one track per encoder instance
        val domain = video.domain
        val enc = LiveVideoEncoder(c, { ns -> track.stamp(clk.toUs(ns, domain)) }, { u: EncodedUnit -> publisher?.video(u) }) { e -> h.post { videoFailed(e) } }
        venc = enc
        video.start(enc, c) { e -> h.post { videoFailed(e) } }
        vRestart.started(nowMs())
    }

    private fun videoFailed(@Suppress("UNUSED_PARAMETER") e: Exception) {
        stopVideo()
        h.postDelayed(::startVideo, vRestart.failed(nowMs()))
    }

    private fun stopVideo() {
        runCatching { video?.stop() }
        venc?.release(); venc = null
    }

    private fun startAudio() {
        if (!running || audio == null) return
        val clk = checkNotNull(clock)
        val enc = LiveAudioEncoder(64_000, { u ->
            publisher?.audio(u)
            val lag = (clk.toUs(System.nanoTime(), PublishClock.Domain.MONOTONIC) - u.ptsUs) / 1000
            audioLagMs.accumulateAndGet(lag, ::maxOf)
        }, {}) { e -> h.post { audioFailed(e) } }
        aenc = enc
        audio.start({ pcm, ns ->
            val us = clk.toUs(ns, PublishClock.Domain.MONOTONIC)
            if (us >= 0) enc.push(if (micGate) pcm else ShortArray(pcm.size), us)
        }) { e -> h.post { audioFailed(e) } }
        aRestart.started(nowMs())
    }

    private fun audioFailed(@Suppress("UNUSED_PARAMETER") e: Exception) {
        runCatching { audio?.stop() }
        aenc?.release(); aenc = null
        h.postDelayed(::startAudio, aRestart.failed(nowMs()))
    }

    /** Muted or in a call: silence keeps the audio track continuous, so nothing re-negotiates when it comes back. */
    override fun micLive(on: Boolean) { micGate = on }

    override fun cue(cue: LiveCue) { onChanged() }

    override fun networkChanged() { publisher?.networkChanged() }

    override fun trimMemory() {}

    /** Heat and battery: rebuild the video encoder for the new step; AUDIO_ONLY stops video, live continues. */
    fun deviceStep(s: DeviceStep) = h.post {
        if (s == step) return@post
        step = s
        if (venc != null || s != DeviceStep.AUDIO_ONLY) { stopVideo(); startVideo() }
        onChanged()
    }.let {}

    private fun configFor(s: DeviceStep): LiveVideoConfig = when (s) {
        DeviceStep.FULL -> cfg
        DeviceStep.LOWER_BITRATE -> cfg.copy(bitrateBps = cfg.bitrateBps / 2)
        DeviceStep.LOWER_FRAME_RATE -> cfg.copy(bitrateBps = cfg.bitrateBps / 2, fps = minOf(cfg.fps, 15))
        DeviceStep.LOWER_RESOLUTION, DeviceStep.AUDIO_ONLY ->
            cfg.copy(width = even(cfg.width / 2), height = even(cfg.height / 2), fps = minOf(cfg.fps, 15), bitrateBps = cfg.bitrateBps / 4)
    }

    private fun even(v: Int) = maxOf(160, v - v % 2)

    override fun stopLive() = h.post {
        running = false
        h.removeCallbacksAndMessages(null)
        stopVideo()
        runCatching { audio?.stop() }; aenc?.release(); aenc = null
        publisher?.stop(); publisher = null
        view = null
    }.let {}

    /** The ISO is recorded by the ISO pipeline, not this rig. */
    override fun stopIso() {}

    override fun release() { stopLive(); h.post { thread.quitSafely() } }
}
