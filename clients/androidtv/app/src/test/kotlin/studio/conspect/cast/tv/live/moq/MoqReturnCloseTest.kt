package studio.conspect.cast.tv.live.moq

import java.util.concurrent.Executor
import java.util.concurrent.RejectedExecutionException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertSame
import org.junit.Test
import studio.conspect.cast.tv.live.session.Lease
import studio.conspect.cast.tv.live.session.LeaseSource

class MoqReturnCloseTest {
    private val lease = Lease("lease-1", 1, "https://relay.invalid/t", "return", 60_000, 0)
    private val deleted = mutableListOf<Lease>()
    private val source = object : LeaseSource {
        override fun acquire(): Lease = error("not used")
        override fun release(lease: Lease) { deleted.add(lease) }
    }

    @Test fun closeQueuesExactlyOneDeleteOutsideThePlayerLifetime() {
        val pending = mutableListOf<Runnable>()
        val release = ReturnLeaseRelease(source, lease, Executor { pending.add(it) })
        release.close()
        release.close()
        assertEquals(0, deleted.size)
        pending.single().run()
        release.close()
        assertEquals(1, pending.size)
        assertSame(lease, deleted.single())
    }

    @Test fun aFullQueueNeverRunsTheDeleteOnTheCallerOrRetriesOnRepeatedClose() {
        var attempts = 0
        val release = ReturnLeaseRelease(source, lease, Executor { attempts++; throw RejectedExecutionException() })
        release.close()
        release.close()
        assertEquals(1, attempts)
        assertEquals(0, deleted.size)
    }
}
