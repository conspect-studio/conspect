package studio.conspect.cast.tv.live.service

/** Delivers a recorder fault once, even if it precedes attachment of the rig's listener. */
internal class IsoRecorderFault {
    private val lock = Any()
    private var callback: (() -> Unit)? = null
    private var reported = false
    private var delivered = false

    var listener: (() -> Unit)?
        get() = synchronized(lock) { callback }
        set(value) {
            val notify = synchronized(lock) { callback = value; pending() }
            notify?.invoke()
        }

    fun report() {
        val notify = synchronized(lock) { reported = true; pending() }
        notify?.invoke()
    }

    private fun pending(): (() -> Unit)? {
        if (!reported || delivered) return null
        return callback?.also { delivered = true }
    }
}
