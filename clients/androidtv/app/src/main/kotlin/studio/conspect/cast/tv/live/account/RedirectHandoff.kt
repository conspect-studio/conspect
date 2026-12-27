package studio.conspect.cast.tv.live.account

/** Main-thread handoff of a single exchange. Never holds the callback URI or tokens. */
internal class RedirectHandoff<T : Any> {
    private var running = false
    private var result: T? = null
    private var observer: ((T) -> Unit)? = null
    val active: Boolean get() = running || result != null

    fun begin(): Boolean {
        if (active) return false
        running = true
        return true
    }

    fun attach(listener: (T) -> Unit) {
        observer = listener
        deliver()
    }

    fun detach(listener: (T) -> Unit) {
        if (observer === listener) observer = null
    }

    fun complete(value: T) {
        check(running)
        running = false
        result = value
        deliver()
    }

    private fun deliver() {
        val value = result ?: return
        val listener = observer ?: return
        result = null
        observer = null
        listener(value)
    }
}
