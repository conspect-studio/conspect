package studio.conspect.cast.tv.live.account

/** Main-thread handoff of a single exchange. Never holds the callback URI or tokens. */
internal class RedirectHandoff<T : Any> {
    private var running = false
    private var result: T? = null
    private var observer: ((T) -> Boolean)? = null
    val active: Boolean get() = running || result != null

    // The browser intent can replace the live request after Android saved the old screen.
    var resumeRequested = false
        private set

    fun requestResume(asked: Boolean) {
        if (asked) resumeRequested = true
    }

    private var lastId: String? = null

    fun begin(id: String): Boolean {
        if (active || lastId == id) return false
        lastId = id
        running = true
        return true
    }

    fun attach(listener: (T) -> Boolean) {
        observer = listener
        deliver()
    }

    fun detach(listener: (T) -> Boolean) {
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
        if (listener(value)) {
            result = null
            observer = null
        }
    }
}
