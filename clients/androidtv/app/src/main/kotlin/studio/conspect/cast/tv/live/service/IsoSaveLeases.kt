package studio.conspect.cast.tv.live.service

/** Main-thread only. Publication and timeout share one completion token per take. */
internal class IsoSaveLeases(
    private val cancelTimeout: (Runnable) -> Unit,
    private val running: () -> Boolean,
    private val onIdle: () -> Unit,
) {
    private val pending = mutableSetOf<Runnable>()
    val active get() = pending.isNotEmpty()

    fun begin(): Runnable = object : Runnable {
        override fun run() {
            if (!pending.remove(this)) return
            cancelTimeout(this)
            if (!active && !running()) onIdle()
        }
    }.also { pending.add(it) }

    fun destroy() {
        pending.forEach(cancelTimeout)
        pending.clear()
    }
}
