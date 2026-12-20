package studio.conspect.cast.tv.iso

import org.junit.Assert.*
import org.junit.Test

class BothActionTest {
    @Test fun everyChoiceDispatchesExactlyOneWriterWithIndependentLiveConsent() {
        for (record in listOf(false, true)) for (live in listOf(false, true)) {
            val action = BothAction(record, live)
            val calls = mutableListOf<Pair<Boolean, Boolean>>()
            fun tap() = action.consume(busy = false, foreground = true, cameraAllowed = true,
                micAllowed = record || live, videoRevoked = false,
                silent = { calls.add(false to it) }, audio = { calls.add(true to it) })
            assertTrue(tap())
            assertFalse(tap())
            assertEquals(listOf(record to live), calls)
        }
    }

    @Test fun denialConsumesActionWithoutFallbackOrRetryOnRestoration() {
        for (record in listOf(false, true)) for (live in listOf(false, true)) {
            for (fault in 0..4) {
                if (fault == 3 && !record && !live) continue
                val action = BothAction(record, live)
                fun tap(failure: Int) = action.consume(failure == 0, failure != 1, failure != 2,
                    failure != 3, failure == 4, { fail("silent fallback") }, { fail("audio fallback") })
                assertFalse(tap(fault))
                assertFalse(tap(-1))
            }
        }
    }

    @Test fun reentrantOrThrowingDispatchStillConsumesTheAction() {
        val action = BothAction(false, true)
        fun tap(open: (Boolean) -> Unit) = action.consume(false, true, true, true, false, open, { fail() })
        assertThrows(IllegalStateException::class.java) {
            tap {
                assertFalse(tap { fail() })
                error("surface refused")
            }
        }
        assertFalse(tap { fail() })
    }
}
