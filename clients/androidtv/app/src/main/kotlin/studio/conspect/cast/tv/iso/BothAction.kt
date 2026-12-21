package studio.conspect.cast.tv.iso

import android.Manifest.permission.CAMERA
import android.Manifest.permission.RECORD_AUDIO
import android.content.Context
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.os.Looper
import android.view.Surface
import studio.conspect.cast.tv.iso.camera.LocalLiveVideo
import studio.conspect.cast.tv.iso.camera.MicChunk

/** Main-thread, single-use selection. A refused action never becomes a queued start. */
internal class BothAction(private val recordMicrophone: Boolean, private val shareMicrophone: Boolean) {
    private var consumed = false
    fun consume(busy: Boolean, foreground: Boolean, cameraAllowed: Boolean, micAllowed: Boolean,
        videoRevoked: Boolean, silent: (Boolean) -> Unit, audio: (Boolean) -> Unit): Boolean {
        if (consumed) return false
        consumed = true
        if (busy || !foreground || !cameraAllowed || videoRevoked) return false
        if ((recordMicrophone || shareMicrophone) && !micAllowed) return false
        if (recordMicrophone) audio(shareMicrophone) else silent(shareMicrophone)
        return true
    }
}

/** Main-thread controls scoped to the original submission, not the currently visible screen. */
internal class TakeStops(val recording: () -> Boolean, val lastSecondary: () -> Unit, val all: () -> Unit)

internal interface SecondaryAudio {
    val orderedSamples: Long
    fun stopLiveMic()
    fun micAllowed(): Boolean
    /** Local source level only. A reading is not evidence of network delivery. */
    fun livePeak(): Int?
    fun poll(out: ShortArray): MicChunk?
}

/** Main-thread local stops. Never infer that a route is authorized or delivering from these flags.
 * A secondary can be starting, so absence of a sample is not a reason to stop its sibling. */
internal class BothControls(private val take: TakeStops, private val revokeVideo: () -> Unit,
    private val revokeMic: () -> Unit, shareMic: Boolean, private val videoRevoked: () -> Boolean = { false }) {
    var videoRequested = true
        private set
    var micRequested = shareMic
        private set
    // Intent changes before a callback can re-enter. Count only normal returns:
    // a failed cutoff must not authorize the recording-only stop shortcut.
    private var pendingCutoffs = if (shareMic) 2 else 1

    private fun cutOff(revoke: () -> Unit) {
        revoke()
        if (--pendingCutoffs == 0) take.lastSecondary()
    }

    fun stopRecording(): Boolean {
        // Camera2 can retire forwarding without a Stop video tap. Reconcile only
        // its one-way cutoff, never an unstarted route or a rejected handoff.
        if (videoRequested && videoRevoked()) stopVideo()
        return take.recording()
    }
    fun stopVideo() {
        if (!videoRequested) return
        videoRequested = false
        cutOff(revokeVideo)
    }
    fun stopMic() {
        if (!micRequested) return
        micRequested = false
        cutOff(revokeMic)
    }
    fun stopSharing() {
        try { stopVideo() } finally { stopMic() }
    }
    fun stopAll() {
        try { stopSharing() } finally { take.all() }
    }
}

internal class BothSubmission(val audio: SecondaryAudio, val controls: BothControls)

/** A fresh, local camera action for an already approved secondary surface. Not a grant
 * or a transport. The owner must keep draining until terminal closure and check both
 * the destination authority and micAllowed again before using borrowed samples. */
internal class LocalBothAction(context: Context, private val cameraId: String, private val video: LocalLiveVideo,
    recordMicrophone: Boolean, shareMicrophone: Boolean, private val preview: Surface? = null,
    private val displayRotation: Int = Surface.ROTATION_0) {
    private val app = context.applicationContext
    private val selection = BothAction(recordMicrophone, shareMicrophone)
    private val needsMic = recordMicrophone || shareMicrophone

    /** Non-null means submitted, not recording or delivering. Observe the controller for completion. */
    fun submit(foreground: () -> Boolean): BothSubmission? {
        check(Looper.myLooper() == Looper.getMainLooper())
        val controller = IsoController.get(app)
        var consumer: BothSubmission? = null
        val visible = { try { foreground() } catch (_: Exception) { false } }
        selection.consume(controller.busy, visible(),
            cameraId.isNotBlank() && app.checkSelfPermission(CAMERA) == PERMISSION_GRANTED,
            !needsMic || app.checkSelfPermission(RECORD_AUDIO) == PERMISSION_GRANTED,
            video.revoked || !video.surface.isValid || preview === video.surface || preview?.isValid == false,
            silent = { share ->
                // Mic start and terminal notifications are posted to main after submit.
                val capture = SilentVideoCapture(app, video, share) { consumer?.controls?.stopMic() }
                val stops = controller.startSilentBoth(cameraId, visible, preview, displayRotation) { options, started, finished ->
                    // Recheck the original choice after asynchronous disk reservation. Do
                    // not make an already-running silent file depend on live audio access.
                    check(!share || app.checkSelfPermission(RECORD_AUDIO) == PERMISSION_GRANTED)
                    capture.open(options, started, finished)
                }
                if (stops != null) consumer = BothSubmission(capture,
                    BothControls(stops, video::stop, capture::stopLiveMic, share) { video.revoked })
            }, audio = { share ->
                val capture = LocalBothCapture(app, video, share, preview, visible, displayRotation) { consumer?.controls?.stopMic() }
                val stops = controller.startBoth(cameraId, visible, capture)
                if (stops != null) consumer = BothSubmission(capture,
                    BothControls(stops, video::stop, capture::stopLiveMic, share) { video.revoked })
            })
        return consumer
    }
}
