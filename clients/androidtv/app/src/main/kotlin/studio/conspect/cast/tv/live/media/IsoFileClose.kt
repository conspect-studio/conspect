package studio.conspect.cast.tv.live.media

import android.os.Handler
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * Runs [close] on the file thread and reports from there, so [onClosed] can never run while the writer is still open.
 * The caller waits at most [timeoutMs]; an expired wait reports nothing, and [onClosed] follows when [close] returns.
 */
internal fun closeThenReport(file: Handler, timeoutMs: Long, close: () -> Boolean, onClosed: (Boolean) -> Unit) {
    val done = CountDownLatch(1)
    file.post {
        val clean = runCatching(close).getOrDefault(false)
        try { onClosed(clean) } finally { done.countDown() }
    }
    done.await(timeoutMs, TimeUnit.MILLISECONDS)
}
