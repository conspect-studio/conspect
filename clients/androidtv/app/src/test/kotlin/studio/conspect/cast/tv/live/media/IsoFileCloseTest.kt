package studio.conspect.cast.tv.live.media

import android.app.Application
import android.os.Handler
import android.os.HandlerThread
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
@LooperMode(LooperMode.Mode.PAUSED)
class IsoFileCloseTest {
    @Test fun anExpiredWaitReportsNothingUntilTheWriterHasClosed() {
        val thread = HandlerThread("close-test").apply { start() }
        val release = CountDownLatch(1)
        val reports = LinkedBlockingQueue<Boolean>()
        try {
            closeThenReport(Handler(thread.looper), 50, { release.await(); true }) { reports.add(it) }
            assertTrue("reported while still closing", reports.isEmpty())
            release.countDown()
            assertEquals(true, reports.poll(5, TimeUnit.SECONDS))
        } finally {
            release.countDown()
            thread.quitSafely()
        }
    }
}
