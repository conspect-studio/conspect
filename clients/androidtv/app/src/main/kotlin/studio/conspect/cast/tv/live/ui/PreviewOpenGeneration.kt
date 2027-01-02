package studio.conspect.cast.tv.live.ui

/** Per-open callback gate: detach invalidates callbacks but holds the gate until open resolves. */
internal class PreviewOpenGeneration {
    private var generation = 0L
    private var attached = false
    private var pendingOpen: Long? = null
    private var deferredRelease: (() -> Unit)? = null

    @Synchronized fun attach(release: () -> Unit): Long? {
        if (attached || pendingOpen != null) return null
        attached = true
        val next = ++generation
        pendingOpen = next
        deferredRelease = release
        return next
    }

    /** Detach resources now, but do not release the shared camera gate while openCamera is unresolved. */
    @Synchronized fun detach(expected: Long): (() -> Unit)? {
        if (!attached || generation != expected) return null
        attached = false
        generation++
        return if (pendingOpen == expected) null else deferredRelease.also { deferredRelease = null }
    }

    /** Called by onOpened/onError/onDisconnected or when openCamera throws synchronously. */
    @Synchronized fun resolved(expected: Long): (() -> Unit)? {
        if (pendingOpen != expected) return null
        pendingOpen = null
        return if (attached && generation == expected) null else deferredRelease.also { deferredRelease = null }
    }

    @Synchronized fun isCurrent(expected: Long): Boolean = attached && generation == expected
    @Synchronized fun hasPendingOpen(expected: Long): Boolean = pendingOpen == expected
}
