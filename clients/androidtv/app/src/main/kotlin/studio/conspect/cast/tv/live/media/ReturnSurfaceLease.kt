package studio.conspect.cast.tv.live.media

/** One decoder at a time. A granted ticket stays held until codec teardown acknowledges it. */
internal class ReturnSurfaceLease<T>(val target: T, private val free: () -> Unit) {
    private val lock = Any()
    private var holder: Ticket? = null
    private var waiter: Ticket? = null
    private var retired = false

    internal inner class Ticket(private val granted: (Ticket) -> Unit) {
        internal fun grant() = granted(this)

        /** Cancel a queued request. A granted request must instead use [giveBack] after cleanup. */
        fun cancelWaiting() = synchronized(lock) { if (waiter === this) waiter = null }

        fun giveBack() {
            val (next, dispose) = synchronized(lock) {
                if (holder !== this) return
                val next = waiter
                waiter = null
                holder = next
                next to retired
            }
            if (dispose) free() else next?.grant()
        }
    }

    /** A new pending request replaces the old one. The callback may run before this returns. */
    fun borrow(onGrant: (Ticket) -> Unit): Ticket? {
        val ticket = Ticket(onGrant)
        val immediate = synchronized(lock) {
            if (retired) return null
            if (holder == null) { holder = ticket; true }
            else { waiter = ticket; false }
        }
        if (immediate) ticket.grant()
        return ticket
    }

    fun retire() {
        val dispose = synchronized(lock) {
            if (retired) return
            retired = true
            waiter = null
            holder == null
        }
        if (dispose) free()
    }
}
