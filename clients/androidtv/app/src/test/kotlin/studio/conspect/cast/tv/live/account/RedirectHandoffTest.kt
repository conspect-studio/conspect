package studio.conspect.cast.tv.live.account

import org.junit.Assert.*
import org.junit.Test

class RedirectHandoffTest {
    @Test fun recreationTransfersResultWithoutSecondExchange() {
        for (completeBeforeAttach in listOf(false, true)) {
            val handoff = RedirectHandoff<String>()
            val results = mutableListOf<String>()
            val old: (String) -> Unit = { fail("retired screen received $it") }
            assertTrue(handoff.begin())
            handoff.attach(old)
            handoff.detach(old)
            assertFalse(handoff.begin())
            if (completeBeforeAttach) handoff.complete("done")
            handoff.attach { results += it }
            handoff.detach(old)
            if (!completeBeforeAttach) handoff.complete("done")
            handoff.attach { fail("result replayed") }
            assertEquals(listOf("done"), results)
            assertFalse(handoff.active)
        }
    }
}
