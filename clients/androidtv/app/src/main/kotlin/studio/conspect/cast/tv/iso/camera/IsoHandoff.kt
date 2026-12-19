package studio.conspect.cast.tv.iso.camera

/** Launch must either accept the job once or throw before starting it. In the latter
 * case prefer synchronous cleanup over abandoning an open recorder and microphone. */
internal fun finalizeRecorder(
    launch: (() -> Unit) -> Unit,
    stop: () -> Unit,
    release: () -> Unit,
    dispatch: (() -> Unit) -> Unit,
    completed: (Boolean, Boolean) -> Unit,
) {
    val job = {
        val stopped = runCatching(stop).isSuccess
        val released = runCatching(release).isSuccess
        dispatch { completed(stopped, released) }
    }
    try {
        launch(job)
    } catch (_: RuntimeException) {
        job()
    } catch (_: OutOfMemoryError) {
        // Android may reject native thread creation when out of thread resources.
        job()
    }
}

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

/** Camera worker transitions. Report the file independently, but join both native owners
 * before reporting the whole session. Only the microphone access query crosses threads. */
internal class IsoFinishBarrier(private val finish: (IsoReason, Boolean) -> Unit) {
    private var pending = false
    private var reason: IsoReason? = null
    private var finalized: Boolean? = null
    private var error = false
    private var done = false
    @Volatile private var recorderReleased = false

    // Access checks also run on main. The continuing surface carries video only.
    fun requiresMicrophone(optedIn: Boolean) = optedIn && !recorderReleased

    /** Recorder callbacks run on its creating camera looper. Before transfer the recorder
     * may still be a Camera2 target; after transfer a file-local error need not retire video.
     * Remember failures even if an ordinary Stop already won the session request race. */
    fun recorderFault(serverDied: Boolean = false, stopAll: () -> Unit) {
        if (done || recorderReleased) return
        error = true
        if (!pending || serverDied) stopAll()
    }

    /** A failed file stop is local after the recorder is released. Uncertain microphone
     * ownership still requires stopping everything. Deliver the file result before joining. */
    fun saved(
        stopped: Boolean, released: Boolean, cause: IsoReason = IsoReason.STOPPED,
        stopAll: () -> Unit = {}, report: (IsoReason, Boolean) -> Unit = { _, _ -> },
    ) {
        check(pending)
        recorderReleased = released
        if (!released) stopAll()
        pending = false
        finalized = stopped
        error = error || !stopped || !released
        report(if (error) IsoReason.ERROR else cause, stopped)
        checkDone()
    }
    fun start() { pending = true }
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
