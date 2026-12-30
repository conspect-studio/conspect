package studio.conspect.cast.tv.live.service

/** Rig-thread ISO ownership and async-open fencing. */
internal class IsoLifecycle {
    private var generation = 0L
    var wanted: Boolean = false
        private set
    var openPending: Boolean = false
        private set

    fun start(): Long {
        val token = restart()
        openPending = false
        return token
    }

    fun stop(): Long {
        wanted = false
        openPending = false
        return ++generation
    }

    fun restart(): Long {
        wanted = true
        openPending = true
        return ++generation
    }

    fun isCurrent(token: Long): Boolean = wanted && generation == token

    fun isOpening(token: Long): Boolean = isCurrent(token) && openPending

    fun accepted(token: Long): Boolean {
        if (!isOpening(token)) return false
        openPending = false
        return true
    }

    fun failed(token: Long): Boolean {
        if (!isOpening(token)) return false
        openPending = false
        wanted = false
        ++generation
        return true
    }

    fun acceptedCurrent(token: Long): Boolean = wanted && !openPending && generation == token
}
