package studio.conspect.cast.tv.live.media

/**
 * The fault boundary of the live media threads (lead, run 51890651300: one unexpected throw on the camera thread took
 * the whole process down, and with it sound, live and the ISO). Every callback on a camera, mic, encoder, decoder, ISO
 * or rig thread runs inside [guard]: an unexpected Throwable becomes "this source failed" for that source only (its
 * owner restarts it), is logged by class name (never a message: it could carry a URL), and never reaches the thread's
 * uncaught handler.
 */
internal object Faults {
    /** Where fault lines go; tests replace it. No message text, only the source and the class. */
    @Volatile var sink: (String) -> Unit = { line -> runCatching { android.util.Log.w("LiveFault", line) } }

    /**
     * Debug lab only (never set in a release build): the next pass through the named callback throws once, so the
     * emulator round can prove that each source fails alone and comes back.
     */
    @Volatile var inject: String? = null

    /** Throws once if [point] is the injected fault point. */
    fun maybeThrow(point: String) {
        if (inject == point) { inject = null; throw InjectedFault(point) }
    }

    fun report(source: String, t: Throwable) { sink("source $source failed: ${t.javaClass.simpleName}") }
}

/** The lab's injected fault (an Error, like the unexpected ones the boundary exists for). */
internal class InjectedFault(point: String) : Error("injected at $point")

/** A Throwable that is not an Exception, carried to an owner whose failure path takes an Exception. */
internal class SourceFault(val source: String, cause: Throwable) : RuntimeException(source, cause)

internal fun Throwable.asException(source: String): Exception = this as? Exception ?: SourceFault(source, this)

/**
 * Runs [block]; any Throwable is logged as [source] failing and handed to [onFail] (which must restart only that
 * source). Returns null after a fault. [onFail] throwing is logged too and never escapes.
 */
internal inline fun <T> guard(source: String, onFail: (Exception) -> Unit, block: () -> T): T? = try {
    Faults.maybeThrow(source)
    block()
} catch (t: Throwable) {
    Faults.report(source, t)
    try { onFail(t.asException(source)) } catch (t2: Throwable) { Faults.report("$source.onFail", t2) }
    null
}

/**
 * A Handler whose every message (posts, delayed posts, Camera2 callbacks delivered through it) runs inside [guard]:
 * a throw drops that one message, is logged, and goes to [onFail]; the looper keeps running.
 */
internal class GuardedHandler(looper: android.os.Looper, private val source: String,
    private val onFail: (Exception) -> Unit = {}) : android.os.Handler(looper) {
    override fun dispatchMessage(msg: android.os.Message) { guard(source, onFail) { super.dispatchMessage(msg) } }
}

/**
 * A MediaCodec callback with every method inside [guard]. Needed besides [GuardedHandler]: MediaCodec delivers its
 * callbacks through its own handler on the given looper, never through the Handler instance passed to setCallback.
 */
internal fun guarded(source: String, onFail: (Exception) -> Unit, cb: android.media.MediaCodec.Callback): android.media.MediaCodec.Callback =
    object : android.media.MediaCodec.Callback() {
        override fun onInputBufferAvailable(c: android.media.MediaCodec, index: Int) { guard(source, onFail) { cb.onInputBufferAvailable(c, index) } }
        override fun onOutputBufferAvailable(c: android.media.MediaCodec, index: Int, info: android.media.MediaCodec.BufferInfo) {
            guard(source, onFail) { cb.onOutputBufferAvailable(c, index, info) }
        }
        override fun onError(c: android.media.MediaCodec, e: android.media.MediaCodec.CodecException) { guard(source, onFail) { cb.onError(c, e) } }
        override fun onOutputFormatChanged(c: android.media.MediaCodec, format: android.media.MediaFormat) {
            guard(source, onFail) { cb.onOutputFormatChanged(c, format) }
        }
    }
