package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Test

class RigIsoRecorderRollbackTest {
    @Test fun aThrowingReleaseDoesNotStrandTheOthersOrReplaceTheCause() {
        val released = mutableListOf<String>()
        val rollback = RigIsoRecorderRollback(object : RigIsoRecorderHooks {})
        val cleanup = IllegalStateException("release")
        rollback.own("first", "first") { released += it }
        rollback.own("second", "second") { throw cleanup }
        rollback.own("third", "third") { released += it }
        val cause = RuntimeException("construction")

        rollback.unwind(cause)
        rollback.unwind(cause)

        assertEquals(listOf("third", "first"), released)
        assertArrayEquals(arrayOf<Throwable>(cleanup), cause.suppressed)
    }
}
