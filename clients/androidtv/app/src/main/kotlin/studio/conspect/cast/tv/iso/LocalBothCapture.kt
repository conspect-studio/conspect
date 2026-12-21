package studio.conspect.cast.tv.iso

import android.Manifest.permission.CAMERA
import android.content.Context
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.os.Handler
import android.os.Looper
import android.view.Surface
import studio.conspect.cast.tv.iso.camera.*
import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.util.concurrent.atomic.AtomicBoolean

/** Main-thread join. A secondary microphone never writes the file or delays its handoff. */
internal class SilentRoute(private val stopMic: () -> Unit, private val finished: (IsoResult) -> Unit,
    private val retireMic: () -> Unit = {}) {
    private var micOpen = false
    private var stopping = false
    @Volatile private var camera: IsoResult? = null
    private var saved: ((BothResult) -> Unit)? = null
    private var reported = false
    private var done = false

    fun cameraClosedCleanly() = camera.cleanStop()
    fun micStarted() { check(!stopping && camera == null); micOpen = true }
    fun micClosed() {
        micOpen = false
        // Retire the original submission's request, not just the PCM source. Otherwise
        // Stop recording can wait for a handoff to a microphone that already ended.
        retireMic()
        join()
    }
    fun stop() {
        if (!stopping && micOpen) stopMic()
        stopping = true
    }
    fun handoff(callback: (BothResult) -> Unit) { saved = callback }
    fun fileClosed(result: IsoResult) {
        if (reported || saved == null) return
        reported = true
        saved!!(BothResult(result, false) { _, _, _ -> error("silent take has no audio inputs") })
    }
    fun cameraClosed(result: IsoResult) {
        camera = result
        fileClosed(result)
        if (saved == null || result.reason != IsoReason.STOPPED) stop()
        join()
    }
    private fun join() {
        val result = camera ?: return
        if (micOpen || done) return
        done = true
        finished(result)
    }
}

// Only apply to the terminal CameraRun result. A close timeout reports ERROR.
private fun IsoResult?.cleanStop() = this != null && reason == IsoReason.STOPPED && releaseConfirmed

/** The MP4 writer never receives microphone data. A separately selected microphone
 * can only populate the revocable latest-chunk consumer, not an ordered queue. */
internal class SilentVideoCapture(context: Context, private val video: LocalLiveVideo, shareMicrophone: Boolean,
    private val retireMic: () -> Unit) : SecondaryAudio {
    private val app = context.applicationContext
    private val revoked = AtomicBoolean(!shareMicrophone)
    @Volatile private var source: LocalMicSource? = null
    private var opened = false

    override val orderedSamples get() = 0L
    override fun stopLiveMic() { revoked.set(true); source?.stopLive() }
    override fun micAllowed() = !revoked.get() && source?.allowed() == true
    override fun livePeak() = if (revoked.get()) null else source?.livePeak()
    override fun poll(out: ShortArray) = if (micAllowed()) source?.poll(out) else null

    fun open(options: IsoStart, started: () -> Unit, finished: (IsoResult) -> Unit): IsoStop {
        require(!options.microphone)
        check(!opened && Looper.myLooper() == Looper.getMainLooper())
        opened = true
        val route = SilentRoute(::stopLiveMic, finished, retireMic)
        val recorder = LocalIsoRecorder.startFromLocalAction(app, options.cameraId, options.output,
            options.isForeground, video, microphone = false, onStarted = started, preview = options.preview,
            displayRotation = options.displayRotation,
            onStartRequested = {
                if (!revoked.get() && options.isForeground()) {
                    try {
                        val mic = LocalMicSource.startFromLocalAction(app, options.isForeground) { _, _ ->
                            revoked.set(true)
                            route.micClosed()
                        }
                        route.micStarted()
                        source = mic
                        if (revoked.get()) mic.stopLive()
                    } catch (_: Exception) {
                        stopLiveMic()
                        route.micClosed()
                    }
                }
            }, onFinished = route::cameraClosed)
        return object : IsoStop {
            override fun cameraClosedCleanly() = route.cameraClosedCleanly()
            override fun request(reason: IsoReason) {
                stopLiveMic()
                route.stop()
                when (reason) {
                    IsoReason.STOPPED -> recorder.stop()
                    IsoReason.CANCELLED -> recorder.cancel()
                    IsoReason.PERMISSION_LOST -> recorder.permissionLost()
                    else -> recorder.foregroundLost()
                }
            }

            override fun stopIsoKeepingLive(saved: (BothResult) -> Unit): Boolean {
                if (!options.isForeground() || !beginIsoHandoff(video.acceptingFrames, micAllowed(),
                        replaceVideo = { recorder.stopIsoKeepingLive(route::fileClosed) }, closeCamera = recorder::stop)) return false
                route.handoff(saved)
                return true
            }
        }
    }
}

/** Do not replace a rejected video handoff with a whole-camera stop. Only close
 * the camera here if its secondary consumer has already been revoked. */
internal fun beginIsoHandoff(videoActive: Boolean, micActive: Boolean,
    replaceVideo: () -> Boolean, closeCamera: () -> Unit): Boolean {
    if (videoActive) return replaceVideo()
    if (!micActive) return false
    closeCamera()
    return true
}

/** Recording audio is required by this backend. The secondary microphone needs its
 * own local choice before capture, never a late attachment. No transport. */
internal class LocalBothCapture(context: Context, private val video: LocalLiveVideo,
    shareMicrophone: Boolean, private val preview: Surface?, private val visible: () -> Boolean,
    private val displayRotation: Int,
    private val retireMic: () -> Unit) : BothCapture, SecondaryAudio {
    private val app = context.applicationContext
    private val main = Handler(Looper.getMainLooper())
    private val micRevoked = AtomicBoolean(!shareMicrophone)
    @Volatile private var source: LocalMicSource? = null
    @Volatile private var writer: SharedWriter? = null
    private var opened = false

    override val orderedSamples get() = writer?.samples ?: 0L
    fun stopLiveVideo() = video.stop()
    override fun stopLiveMic() {
        micRevoked.set(true)
        source?.stopLive()
    }
    override fun micAllowed() = !micRevoked.get() && source?.allowed() == true
    override fun livePeak() = if (micRevoked.get()) null else source?.livePeak()
    override fun poll(out: ShortArray) = if (micAllowed()) source?.poll(out) else null

    override fun open(cameraId: String, take: IsoClipStore.SharedTake, foreground: () -> Boolean,
        started: () -> Unit, writerFailed: () -> Unit, microphoneReleased: () -> Unit,
        finished: (BothResult) -> Unit): IsoStop {
        check(!opened && Looper.myLooper() == Looper.getMainLooper())
        opened = true
        return Run(take, foreground, started, writerFailed, microphoneReleased, finished).apply { begin(cameraId) }
    }

    private inner class Run(val take: IsoClipStore.SharedTake, val foreground: () -> Boolean,
        val started: () -> Unit, val writerFailed: () -> Unit, val microphoneReleased: () -> Unit,
        val finished: (BothResult) -> Unit) : IsoStop {
        private lateinit var recorder: LocalIsoRecorder
        private var reason: IsoReason? = null
        @Volatile private var camera: IsoResult? = null
        private var audio: SharedWriter.Result? = null
        private var micClosed = false
        private var micClean = false
        private var overflowReleased = false
        private var deniedMic = false
        private var deniedReleased = false
        @Volatile private var recordingStarted = false
        private var releaseReported = false
        private var boundary: Long? = null
        private var done = false
        private var detached: IsoResult? = null
        private var handoff: ((BothResult) -> Unit)? = null
        private var reported = false
        private var closingCameraForIso = false

        override fun cameraClosedCleanly() = camera.cleanStop()
        override fun latestPeak() = if (reason == null && handoff == null) source?.isoPeak() else null

        override fun stopDeniedMicKeepingVideo(): Boolean {
            val mic = source ?: return false
            if (!recordingStarted || done || reason != null || camera != null || !video.acceptingFrames ||
                !visible() || app.checkSelfPermission(CAMERA) != PERMISSION_GRANTED) return false
            if (!deniedMic) {
                deniedMic = true
                mic.permissionLost() // purge both queues before retiring controls or requesting handoff
                stopLiveMic()
                retireMic()
            }
            return video.acceptingFrames && reason == null
        }

        fun begin(cameraId: String) {
            // CameraRun checks CAMERA, lock and interactivity independently. The audio
            // writer still uses the full combined permission predicate below.
            recorder = LocalIsoRecorder.startFromLocalAction(app, cameraId, take.video,
                { if (recordingStarted) visible() else foreground() }, video,
                onStartRequested = ::beginAudio, preview = preview, displayRotation = displayRotation,
                onStarted = {
                    if (reason == null && writer != null) {
                        recordingStarted = true
                        started()
                    }
                }) {
                camera = it
                // Mic-only continuation has no replacement camera sequence. The file is
                // ready only when the ordinary camera close reports recorder release.
                if (closingCameraForIso) detached = it
                if (reason == null && (handoff == null || it.reason != IsoReason.STOPPED)) request(IsoReason.ERROR)
                join()
            }
        }

        private fun beginAudio() {
            if (reason != null || done) return
            try {
                check(foreground())
                val closed: (IsoReason, Boolean) -> Unit = { cause, released ->
                    micClosed = true
                    micClean = released && cause == IsoReason.STOPPED
                    overflowReleased = source?.releasedAfterOverflow(cause, released) == true
                    deniedReleased = released && cause == IsoReason.PERMISSION_LOST && stopDeniedMicKeepingVideo()
                    if (deniedReleased && handoff == null) writerFailed()
                    // The writer may close the last ISO-only microphone before its own
                    // completion reaches main. A full private queue also fails the
                    // writer, but confirmed sensor release need not revoke live video.
                    if (reason == null && !micClean && !overflowReleased && !deniedReleased) request(IsoReason.ERROR)
                    join()
                }
                val mic = if (micRevoked.get()) LocalMicSource.startRecordingFromLocalAction(app, foreground, closed)
                    else LocalMicSource.startBothFromLocalAction(app, foreground, closed)
                source = mic
                if (micRevoked.get()) mic.stopLive()
                writer = SharedWriter.start(mic, take.audio) { result ->
                    main.post {
                        audio = result
                        if (!result.complete && mic.isoReason == IsoReason.PERMISSION_LOST) stopDeniedMicKeepingVideo()
                        if (reason == null && !result.complete) writerFailed()
                        if (reason == null && handoff == null) request(IsoReason.ERROR)
                        join()
                    }
                }
            } catch (_: Exception) { request(IsoReason.ERROR) }
        }

        override fun stopIsoKeepingLive(saved: (BothResult) -> Unit): Boolean {
            val encoder = writer ?: return false
            val failed = deniedMic || audio?.complete == false
            if (done || reason != null || handoff != null) return false
            if (deniedMic) {
                if (!visible() || !video.acceptingFrames || app.checkSelfPermission(CAMERA) != PERMISSION_GRANTED) return false
            } else if (!foreground()) return false
            if (!failed && source?.isoAllowed() != true) return false
            if (!beginIsoHandoff(video.acceptingFrames, micAllowed(),
                    replaceVideo = { recorder.stopIsoKeepingLive { detached = it; join() } },
                    closeCamera = { closingCameraForIso = true; recorder.stop() })) return false
            handoff = saved
            if (!failed) {
                boundary = encoder.stop()
                // A concurrent writer failure can already have purged the queue. Its
                // completion reports failure after this handoff has returned to main.
            }
            return true
        }

        override fun request(reason: IsoReason) {
            if (this.reason != null || done) return
            this.reason = reason
            stopLiveVideo()
            stopLiveMic()
            if (handoff == null) {
                if (reason == IsoReason.STOPPED) boundary = writer?.stop() else writer?.abort()
            }
            if (writer == null) source?.stop()
            if (camera == null) when (reason) {
                IsoReason.STOPPED -> recorder.stop()
                IsoReason.CANCELLED -> recorder.cancel()
                else -> recorder.foregroundLost()
            }
        }

        private fun join() {
            // A writer fault can initiate the handoff after the mic already closed.
            if (!releaseReported && handoff != null && (micClean || overflowReleased || deniedReleased) && audio != null && reason == null) {
                releaseReported = true
                microphoneReleased()
            }
            val iso = detached
            if (!reported && iso != null && audio != null) {
                reported = true
                checkNotNull(handoff)(outcome(iso, true))
            }
            val result = camera ?: return
            if (done || (source != null && !micClosed) || (writer != null && audio == null)) return
            done = true
            finished(outcome(result, micClean && reason == IsoReason.STOPPED))
        }

        private fun outcome(result: IsoResult, stopped: Boolean): BothResult {
            val videoNs = result.clock?.startElapsedNs ?: 0L
            val audioNs = source?.startElapsedNs ?: 0L
            val ready = stopped && audio?.complete == true && boundary == audio?.samples && videoNs > 0 && audioNs > 0
            val encodedPackets = audio?.packets ?: 0
            return BothResult(result, ready) { v, a, out -> muxSharedTake(v, a, out, videoNs, audioNs, encodedPackets) }
        }
    }
}
