package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

/** Lead (#1070): a size step that could not be made is tried again after 10 s, 30 s, then every 60 s. */
class StepRetryTest {
    @Test fun backoffThenStartsOverOnSuccess() {
        val r = StepRetry()
        assertEquals(listOf(10_000L, 30_000L, 60_000L, 60_000L), List(4) { r.failed() })
        r.succeeded()
        assertEquals(10_000L, r.failed())
    }
}
