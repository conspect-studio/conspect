package studio.conspect.cast.tv.iso.camera

/** Camera worker only. Once replacement starts, no callback may re-submit the recorder. */
internal class IsoHandoff(
    private val submit: () -> Int,
    private val drained: () -> Unit,
    private val fail: () -> Unit,
) {
    private var original: Int? = null
    private var replacement: Int? = null
    private var failed = false

    fun begin(sequence: Int) {
        original = sequence
        try {
            replacement = submit()
        } catch (_: Exception) {
            abort()
        }
    }

    fun ended(id: Int) {
        if (failed) return
        when (id) {
            replacement -> abort()
            original -> {
                original = null
                drained()
            }
        }
    }

    fun timeout() { if (original != null) abort() }
    fun abort() {
        if (failed) return
        failed = true
        fail()
    }
}

/** Camera worker only. Close camera independently of a potentially slow recorder stop, but
 * do not publish the terminal file result until both native owners have finished. */
internal class IsoFinishBarrier(private val finish: (IsoReason, Boolean) -> Unit) {
    private var pending = false
    private var reason: IsoReason? = null
    private var finalized: Boolean? = null
    private var error = false
    private var done = false

    fun start() { pending = true }
    fun saved(stopped: Boolean, released: Boolean) {
        pending = false
        finalized = stopped
        error = !stopped || !released
        checkDone()
    }
    fun closed(cause: IsoReason, saved: Boolean) {
        reason = cause
        if (finalized == null) finalized = saved
        checkDone()
    }
    private fun checkDone() {
        val cause = reason ?: return
        if (pending || done) return
        done = true
        finish(if (error) IsoReason.ERROR else cause, finalized == true)
    }
}
