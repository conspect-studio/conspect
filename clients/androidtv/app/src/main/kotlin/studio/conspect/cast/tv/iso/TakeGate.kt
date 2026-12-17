package studio.conspect.cast.tv.iso

/** Confine transitions to the main thread. The camera worker reads only Take.enabled(). */
internal class TakeGate {
    internal class Take(val cameraId: String, val microphone: Boolean) {
        @Volatile private var valid = true
        fun enabled() = valid
        fun invalidate() { valid = false }
    }

    private var current: Take? = null
    private var recording = false

    /** Call only from the local Start action, after permission and foreground checks. */
    fun begin(cameraId: String, microphone: Boolean): Take? {
        if (current != null || cameraId.isBlank()) return null
        return Take(cameraId, microphone).also { current = it }
    }

    fun started(take: Take): Boolean {
        if (take !== current || recording || !take.enabled()) return false
        recording = true
        return true
    }

    /** Invalidate immediately, including while a file reservation is still pending. */
    fun stop(): Boolean {
        val take = current ?: return false
        if (!take.enabled()) return false
        take.invalidate()
        return true
    }

    /** Release ownership only after recorder shutdown and file disposition. */
    fun finished(take: Take): Boolean {
        if (take !== current) return false
        take.invalidate()
        current = null
        recording = false
        return true
    }
}
