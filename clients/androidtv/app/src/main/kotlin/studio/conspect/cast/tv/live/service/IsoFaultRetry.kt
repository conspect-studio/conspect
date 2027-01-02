package studio.conspect.cast.tv.live.service

/** Rig-thread fault retry gate, shared by LiveRig and its tests. */
internal class IsoFaultRetry {
    private var generation: Long? = null
    private var microphone: Boolean = false

    fun schedule(token: Long, mic: Boolean) { generation = token; microphone = mic }
    fun cancel() { generation = null; microphone = false }

    /** Clear and return the retry only when camera is ready and lifecycle still owns it. */
    fun takeIfReady(cameraOn: Boolean, isCurrent: (Long) -> Boolean): Pair<Long, Boolean>? {
        val token = generation ?: return null
        if (!isCurrent(token)) { cancel(); return null }
        if (!cameraOn) return null
        val result = token to microphone
        cancel()
        return result
    }

    val pending: Boolean get() = generation != null
}

/** A video encoder/step transition must keep a camera required by a pending ISO, even before a take exists. */
internal fun cameraRequiredForIso(isoPresent: Boolean, isoWanted: Boolean): Boolean = isoPresent || isoWanted
