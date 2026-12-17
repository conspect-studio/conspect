package studio.conspect.cast.tv.iso.camera

import android.view.Surface
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/**
 * One explicit local opt-in, video only. The caller owns a dedicated, continuously drained
 * 1280x720/30 adapter (never a network-backed or blocking consumer). Drop queued frames and
 * recheck [acceptingFrames] before forwarding. Keep the surface valid for the whole session.
 * [stop] revokes forwarding immediately; camera request replacement is asynchronous.
 * [onDetached] runs once on main: true = no outstanding live Camera2 sequence, NOT a promise
 * that downstream buffers are empty. False = unconfirmed; keep draining and discarding.
 * No callback, including a failure, transfers ownership of the surface to the recorder.
 */
internal class LocalLiveVideo(
    internal val surface: Surface,
    internal val onDetached: (Boolean) -> Unit,
) : LiveOptIn()

internal open class LiveOptIn {
    private val claimed = AtomicBoolean()
    private val stopped = AtomicBoolean()
    private val signal = AtomicReference<(() -> Unit)?>(null)
    @Volatile private var started = false
    val acceptingFrames: Boolean get() = started && !stopped.get()
    internal val revoked: Boolean get() = stopped.get()

    fun stop() {
        if (stopped.compareAndSet(false, true)) signal.getAndSet(null)?.invoke()
    }

    internal fun claim() = check(claimed.compareAndSet(false, true)) { "Live opt-in already used" }
    internal fun bind(detach: () -> Unit) {
        signal.set(detach)
        if (revoked) signal.getAndSet(null)?.invoke()
    }
    internal fun activate() { started = true }
    internal fun retire() {
        stopped.set(true)
        signal.set(null)
    }
}

internal fun liveCombinationAllowed(count: Int, sdk: Int, supported: () -> Boolean): Boolean =
    count == 2 || (count == 3 && sdk >= 28 && supported())

/** Camera-worker confined. Never stop repeating, close the session or restart the recorder here. */
internal class LiveRoute<T : Any>(
    private val local: List<T>,
    private val live: T,
    private val submit: (List<T>) -> Int,
    private val report: (Boolean) -> Unit,
) {
    init { require(local.isNotEmpty() && live !in local) }
    private var sequence: Int? = null
    private var ended = false
    private var replaced = false
    private var reported = false
    private var attempts = 0
    val needsRetry get() = attempts > 0 && !replaced && !reported

    fun start() {
        check(!reported && sequence == null)
        sequence = submit(local + live)
    }

    fun detach() {
        if (reported || replaced) return
        if (sequence == null) return finish(true)
        attempts++
        try {
            submit(local)
        } catch (_: Exception) {
            if (attempts >= 3) finish(false)
            return
        }
        replaced = true
        if (ended) finish(true)
    }

    fun sequenceEnded(id: Int) {
        if (id != sequence || reported) return
        ended = true
        if (replaced) finish(true) else detach()
    }

    fun closed() = finish(true)
    fun timeout() = finish(sequence == null || ended)

    private fun finish(drained: Boolean) {
        if (reported) return
        reported = true
        report(drained)
    }
}
