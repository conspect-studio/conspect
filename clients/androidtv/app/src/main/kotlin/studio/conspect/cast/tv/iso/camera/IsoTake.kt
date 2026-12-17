package studio.conspect.cast.tv.iso.camera

import java.io.File

enum class IsoReason { STOPPED, CANCELLED, FOREGROUND_LOST, PERMISSION_LOST, ERROR }

/** finalized means MediaRecorder.stop succeeded, not that the store has validated the tracks. */
data class IsoResult(val output: File, val reason: IsoReason, val finalized: Boolean)

internal fun blocked(foreground: Boolean, camera: Boolean, microphone: Boolean, audio: Boolean) = when {
    !foreground -> IsoReason.FOREGROUND_LOST
    !camera || (microphone && !audio) -> IsoReason.PERMISSION_LOST
    else -> null
}

internal interface Capture {
    fun open()
    fun configure()
    fun start()
    fun stop()
    fun release()
    fun closeCamera()
}

/** Confined to the Camera2 callback looper. Each take owns its callbacks until device closure. */
internal class IsoTake(
    private val capture: Capture,
    private val denied: () -> IsoReason?,
    private val started: () -> Unit,
    private val finished: (IsoReason, Boolean) -> Unit,
) {
    private enum class State { NEW, OPENING, CONFIGURING, RECORDING, CLOSING, DONE }
    private var state = State.NEW
    private var reason: IsoReason? = null
    private var finalized = false

    fun checkAccess() {
        if (reason == null) denied()?.let(::end)
    }

    fun begin() {
        checkAccess()
        if (state != State.NEW) return
        attempt {
            capture.open()
            state = State.OPENING
        }
    }

    // Camera2 has no cancel-open API. Even a disconnect/error may be the first device callback.
    fun opened(failed: Boolean = false) {
        if (state == State.OPENING) {
            state = State.CONFIGURING
            val pending = reason ?: denied()
            if (pending != null || failed) end(pending ?: IsoReason.ERROR)
            else attempt { capture.configure() }
        } else if (failed) end(IsoReason.ERROR)
    }

    fun configured() {
        checkAccess()
        if (state != State.CONFIGURING) return
        attempt {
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
                if (recording) cleanup {
                    capture.stop()
                    finalized = true
                }
                cleanup { capture.release() }
                cleanup { capture.closeCamera() }
            }
        }
    }

    private inline fun cleanup(action: () -> Unit) {
        try {
            action()
        } catch (_: Exception) {
            reason = IsoReason.ERROR
            finalized = false
        }
    }

    fun closed() {
        if (state == State.CLOSING) complete()
    }

    private fun complete() {
        state = State.DONE
        finished(checkNotNull(reason), finalized)
    }
}
