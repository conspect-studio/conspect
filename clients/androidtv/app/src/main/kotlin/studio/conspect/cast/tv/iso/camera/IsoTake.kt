package studio.conspect.cast.tv.iso.camera

import java.io.File
import java.util.concurrent.atomic.AtomicReference

enum class IsoReason { STOPPED, CANCELLED, FOREGROUND_LOST, PERMISSION_LOST, ERROR }

/** finalized means MediaRecorder.stop succeeded, not that the store has validated the tracks. */
data class IsoResult @JvmOverloads constructor(
    val output: File, val reason: IsoReason, val finalized: Boolean, val releaseConfirmed: Boolean = true,
) {
    internal var clock: SensorClock? = null
}

internal fun blocked(foreground: Boolean, camera: Boolean, microphone: Boolean, audio: Boolean) = when {
    !foreground -> IsoReason.FOREGROUND_LOST
    !camera || (microphone && !audio) -> IsoReason.PERMISSION_LOST
    else -> null
}

internal interface Capture {
    fun open()
    fun configure()
    fun start()
    fun stopRepeating()
    fun stop()
    fun release()
    fun closeCamera()
}

/** Only a token, never a camera, surface or activity. An unconfirmed close blocks new runs
 * until process restart, rather than letting a second run compete for a possibly live device. */
internal class CameraGate {
    private val owner = AtomicReference<Any?>(null)
    fun acquire(token: Any) = owner.compareAndSet(null, token)
    fun release(token: Any) = owner.compareAndSet(token, null)
}

/** Confined to the Camera2 callback looper. Each take owns its callbacks until device closure. */
internal class IsoTake(
    private val capture: Capture,
    private val denied: () -> IsoReason?,
    private val started: () -> Unit,
    private val finished: (IsoReason, Boolean) -> Unit,
    private val schedule: (Long, () -> Unit) -> Unit,
    private val gate: CameraGate,
) {
    private enum class State { NEW, OPENING, CONFIGURING, RECORDING, CLOSING, DONE }
    private var state = State.NEW
    private var reason: IsoReason? = null
    private var finalized = false
    private var startAttempted = false
    private val token = Any()
    private var cameraReleased = false
    private var recorderPending = false
    private var releaseFailed = false
    val releaseConfirmed: Boolean get() = !recorderPending && !releaseFailed

    // A recorder can still own the microphone after the camera has closed. Only the
    // camera worker updates this join; a failed release quarantines the process gate.
    fun recorderTransferred() {
        check(!recorderPending && (state == State.RECORDING || state == State.CLOSING))
        recorderPending = true
    }

    fun recorderFinished(released: Boolean) {
        check(recorderPending)
        recorderPending = false
        if (!released) releaseFailed = true
        releaseIfSafe()
    }

    private fun releaseIfSafe() {
        if (cameraReleased && releaseConfirmed) gate.release(token)
    }

    fun checkAccess() {
        if (reason == null) denied()?.let(::end)
    }

    fun begin() {
        checkAccess()
        if (state != State.NEW) return
        if (!gate.acquire(token)) return end(IsoReason.ERROR)
        attempt {
            capture.open()
            state = State.OPENING
            schedule(10_000) {
                if (state == State.OPENING) quarantine()
            }
        }
    }

    // Camera2 has no cancel-open API. Even a disconnect/error may be the first device callback.
    fun opened(failed: Boolean = false) {
        if (state == State.OPENING) {
            state = State.CONFIGURING
            val pending = reason ?: denied()
            if (pending != null || failed) end(pending ?: IsoReason.ERROR)
            else attempt {
                capture.configure()
                schedule(10_000) { if (state == State.CONFIGURING) end(IsoReason.ERROR) }
            }
        } else if (failed) end(IsoReason.ERROR)
    }

    fun configured() {
        checkAccess()
        if (state != State.CONFIGURING) return
        attempt {
            startAttempted = true
            capture.start()
            state = State.RECORDING
            checkAccess()
            if (state == State.RECORDING) started()
        }
    }

    private fun failure(e: Exception) = if (e is SecurityException) IsoReason.PERMISSION_LOST else IsoReason.ERROR

    private inline fun attempt(action: () -> Unit) {
        try {
            action()
        } catch (e: Exception) {
            end(denied() ?: failure(e))
        }
    }

    fun end(cause: IsoReason) {
        if (reason == null) reason = cause
        when (state) {
            State.NEW -> complete()
            State.OPENING, State.CLOSING, State.DONE -> return
            State.CONFIGURING, State.RECORDING -> {
                val recording = state == State.RECORDING
                state = State.CLOSING
                // The repeating request can succeed even when MediaRecorder.start fails.
                if (startAttempted) cleanup { capture.stopRepeating() }
                if (recording) cleanup {
                    capture.stop()
                    finalized = true
                }
                try {
                    capture.release()
                } catch (_: Exception) {
                    releaseFailed = true
                    reason = IsoReason.ERROR
                }
                schedule(2_000) { if (state == State.CLOSING) quarantine() }
                try {
                    capture.closeCamera()
                } catch (_: Exception) {
                    reason = IsoReason.ERROR
                    cleanup { capture.closeCamera() }
                }
            }
        }
    }

    private inline fun cleanup(action: () -> Unit) {
        try {
            action()
        } catch (_: Exception) {
            reason = IsoReason.ERROR
        }
    }

    fun closed() {
        if (state == State.CLOSING) complete()
    }

    private fun quarantine() {
        reason = IsoReason.ERROR
        complete(confirmed = false)
    }

    private fun complete(confirmed: Boolean = true) {
        state = State.DONE
        cameraReleased = confirmed
        releaseIfSafe()
        finished(checkNotNull(reason), finalized)
    }
}
