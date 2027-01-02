package studio.conspect.cast.tv.live.service

import java.util.concurrent.CompletableFuture

/** Register on the rig thread before detaching a take. Only publication, never a join timeout, completes it. */
internal class IsoClosures {
    private val pending = mutableSetOf<CompletableFuture<Unit>>()

    fun begin(): () -> Unit {
        val token = CompletableFuture<Unit>()
        synchronized(pending) { pending.add(token) }
        return {
            token.complete(Unit)
            synchronized(pending) { pending.remove(token) }
        }
    }

    fun afterCurrent(saved: () -> Unit) {
        val snapshot = synchronized(pending) { pending.toTypedArray() }
        CompletableFuture.allOf(*snapshot).thenRun { saved() }
    }
}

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
