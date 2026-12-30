package studio.conspect.cast.tv.live.media

/** Serializes the initial snapshot with updates. Observers must only enqueue work, not call back into the slot. */
internal class ReturnSurfaceSlot<T> {
    private val lock = Any()
    private var current: ReturnSurfaceLease<T>? = null
    private val observers = mutableMapOf<Any, (ReturnSurfaceLease<T>?) -> Unit>()

    fun publish(lease: ReturnSurfaceLease<T>) = synchronized(lock) {
        if (current !== lease) {
            current = lease
            observers.values.forEach { it(lease) }
        }
    }

    /** An older view can finish destruction after its replacement publishes. */
    fun withdraw(lease: ReturnSurfaceLease<T>) = synchronized(lock) {
        if (current === lease) {
            current = null
            observers.values.forEach { it(null) }
        }
    }

    fun observe(callback: (ReturnSurfaceLease<T>?) -> Unit): AutoCloseable {
        val token = Any()
        synchronized(lock) {
            callback(current)
            observers[token] = callback
        }
        return AutoCloseable { synchronized(lock) { observers.remove(token) } }
    }
}
