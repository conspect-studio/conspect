package studio.conspect.cast.tv.live.media

import java.util.concurrent.atomic.AtomicInteger

/**
 * Lifetime of a codec whose input memory another thread writes into (lead, run 51959080246: a native crash when the
 * live video encoder was released while the camera thread was still copying into its input image). Users [enter]
 * before touching the codec's buffers and [exit] after; [close] runs its release exactly once, on the thread of the
 * last user out (or the caller, if none is in). No user can enter after [close], so no buffer is touched after the
 * codec's memory goes. No sleeps, no locks on the media path: one CAS each way. Pure.
 */
internal class UseGate {
    /** Users inside, plus [CLOSED] once closed. */
    private val state = AtomicInteger(0)
    /** The first close's release; a later close never replaces it (lead: it carries RigIsoRecorder's latch). */
    private val onIdle = java.util.concurrent.atomic.AtomicReference<(() -> Unit)?>(null)

    val closed: Boolean get() = state.get() and CLOSED != 0

    /** True: the caller may use the codec until [exit]. False: closed, do not touch it. */
    fun enter(): Boolean {
        while (true) {
            val s = state.get()
            if (s and CLOSED != 0) return false
            if (state.compareAndSet(s, s + 1)) return true
        }
    }

    fun exit() {
        val s = state.decrementAndGet()
        if (s == CLOSED) fire()
    }

    /**
     * Closes the gate; [release] runs when the last user has left (now, if none is in). Later calls do nothing, and
     * their [release] is dropped. Re-entrant: a user inside may call it; the release then runs at that user's [exit].
     * No locks and no waits here, so no caller (a codec callback thread, the camera thread) can deadlock on it.
     */
    fun close(release: () -> Unit) {
        if (!onIdle.compareAndSet(null, release)) return
        while (true) {
            val s = state.get()
            if (s and CLOSED != 0) return
            if (state.compareAndSet(s, s or CLOSED)) { if (s == 0) fire(); return }
        }
    }

    private fun fire() {
        // Exactly once: whoever brings the count to zero after the close.
        if (state.compareAndSet(CLOSED, CLOSED or FIRED)) onIdle.get()?.invoke()
    }

    inline fun <T> use(otherwise: T, block: () -> T): T {
        if (!enter()) return otherwise
        try { return block() } finally { exit() }
    }

    private companion object { const val CLOSED = 1 shl 30; const val FIRED = 1 shl 29 }
}
