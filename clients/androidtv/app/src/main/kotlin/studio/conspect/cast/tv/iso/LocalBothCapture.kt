package studio.conspect.cast.tv.iso

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.view.Surface
import studio.conspect.cast.tv.iso.camera.*
import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.util.concurrent.atomic.AtomicBoolean

/** Do not replace a rejected video handoff with a whole-camera stop. Only close
 * the camera here if its secondary consumer has already been revoked. */
internal fun beginIsoHandoff(videoActive: Boolean, micActive: Boolean,
    replaceVideo: () -> Boolean, closeCamera: () -> Unit): Boolean {
    if (videoActive) return replaceVideo()
    if (!micActive) return false
    closeCamera()
    return true
}

/** One explicitly selected camera + mic for ISO and two local, independently revocable
 * consumers. The surface owner keeps draining until terminal closure. No transport. */
internal class LocalBothCapture(context: Context, private val video: LocalLiveVideo,
    private val preview: Surface? = null) : BothCapture {
    private val app = context.applicationContext
    private val main = Handler(Looper.getMainLooper())
    private val micRevoked = AtomicBoolean()
    @Volatile private var source: LocalMicSource? = null
    @Volatile private var writer: SharedWriter? = null
    private var opened = false

    val orderedSamples get() = writer?.samples ?: 0L
    fun stopLiveVideo() = video.stop()
    fun stopLiveMic() {
        micRevoked.set(true)
        source?.stopLive()
    }
    fun micAllowed() = !micRevoked.get() && source?.allowed() == true
    fun poll(out: ShortArray) = if (micAllowed()) source?.poll(out) else null

    override fun open(cameraId: String, take: IsoClipStore.SharedTake, foreground: () -> Boolean,
        started: () -> Unit, finished: (BothResult) -> Unit): IsoStop {
        check(!opened && Looper.myLooper() == Looper.getMainLooper())
        opened = true
        return Run(take, foreground, started, finished).apply { begin(cameraId) }
    }

    private inner class Run(val take: IsoClipStore.SharedTake, val foreground: () -> Boolean,
        val started: () -> Unit, val finished: (BothResult) -> Unit) : IsoStop {
        private lateinit var recorder: LocalIsoRecorder
        private var reason: IsoReason? = null
        private var camera: IsoResult? = null
        private var audio: SharedWriter.Result? = null
        private var micClosed = false
        private var micClean = false
        private var boundary: Long? = null
        private var done = false
        private var detached: IsoResult? = null
        private var handoff: ((BothResult) -> Unit)? = null
        private var reported = false
        private var closingCameraForIso = false

        override fun latestPeak() = if (reason == null && handoff == null) source?.isoPeak() else null

        fun begin(cameraId: String) {
            recorder = LocalIsoRecorder.startFromLocalAction(app, cameraId, take.video, foreground, video,
                onStartRequested = ::beginAudio, preview = preview,
                onStarted = { if (reason == null && writer != null) started() }) {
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
                val mic = LocalMicSource.startBothFromLocalAction(app, foreground) { cause, released ->
                    micClosed = true
                    micClean = released && cause == IsoReason.STOPPED
                    if (reason == null && (handoff == null || !micClean)) request(IsoReason.ERROR)
                    join()
                }
                source = mic
                if (micRevoked.get()) mic.stopLive()
                writer = SharedWriter.start(mic, take.audio) { result ->
                    main.post {
                        audio = result
                        if (reason == null && (handoff == null || !result.complete)) request(IsoReason.ERROR)
                        join()
                    }
                }
            } catch (_: Exception) { request(IsoReason.ERROR) }
        }

        override fun stopIsoKeepingLive(saved: (BothResult) -> Unit): Boolean {
            val encoder = writer ?: return false
            if (done || reason != null || handoff != null || !foreground() || source?.isoAllowed() != true) return false
            if (!beginIsoHandoff(video.acceptingFrames, micAllowed(),
                    replaceVideo = { recorder.stopIsoKeepingLive { detached = it; join() } },
                    closeCamera = { closingCameraForIso = true; recorder.stop() })) return false
            handoff = saved
            boundary = encoder.stop()
            if (boundary == null) request(IsoReason.ERROR)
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
            return BothResult(result, ready) { v, a, out -> muxSharedTake(v, a, out, videoNs, audioNs) }
        }
    }
}
