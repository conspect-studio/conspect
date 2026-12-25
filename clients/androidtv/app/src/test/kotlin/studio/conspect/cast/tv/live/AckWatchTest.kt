package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Test
import studio.conspect.cast.tv.live.moq.AckWatch
import studio.conspect.cast.tv.live.moq.AckWatch.Verdict.DEAD
import studio.conspect.cast.tv.live.moq.AckWatch.Verdict.OK
import studio.conspect.cast.tv.live.moq.AckWatch.Verdict.SILENT

/** Lead (#1070): a dead path with the network still "up" must end "Sending" within about 2 s. */
class AckWatchTest {
    @Test fun aPeerThatAcknowledgesIsAlive() {
        val w = AckWatch()
        var t = 0L
        for (i in 0..40) { assertEquals(OK, w.sample(10L * i, 5L * i, t)); t += 250 }
    }

    @Test fun sendingIntoSilenceIsDeadWithin1500msAndUnconfirmedAfter300ms() {
        val w = AckWatch()
        assertEquals(OK, w.sample(100, 50, 0))
        assertEquals(OK, w.sample(110, 50, 250))      // silent since 250
        assertEquals(SILENT, w.sample(120, 50, 750))  // 500 ms silent
        assertEquals(SILENT, w.sample(130, 50, 1_500))
        assertEquals(DEAD, w.sample(140, 50, 1_750))  // 1.5 s silent: down within 2 s of the last reply
    }

    @Test fun nothingSentIsNeverSilenceAndAnyReplyResets() {
        val w = AckWatch()
        w.sample(100, 50, 0)
        assertEquals(OK, w.sample(100, 50, 5_000))
        w.sample(110, 50, 5_250)
        assertEquals(SILENT, w.sample(120, 50, 6_000))
        assertEquals(OK, w.sample(130, 51, 6_250))
        assertEquals(OK, w.sample(140, 51, 6_500))
        assertEquals(SILENT, w.sample(150, 51, 7_000))
    }

    @Test fun missingCountersNeverDeclareDeath() {
        val w = AckWatch()
        assertEquals(OK, w.sample(null, null, 0))
        assertEquals(OK, w.sample(null, 5, 10_000))
    }
}
