package studio.conspect.cast.tv.live.media

import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead, run 51890651300: an unexpected throw on one media thread must fail that source only, never the process. */
class FaultsTest {
    private val lines = ArrayList<String>()
    private val before = Faults.sink
    init { Faults.sink = { lines += it } }
    @After fun restore() { Faults.sink = before; Faults.inject = null }

    @Test fun anErrorBecomesThisSourceFailed() {
        val failed = ArrayList<Exception>()
        val r = guard("camera", { failed += it }) { throw IllegalStateException("Image is already closed") }
        assertNull(r)
        assertEquals(listOf("source camera failed: IllegalStateException"), lines)
        assertTrue(failed.single() is IllegalStateException)
    }

    @Test fun aNonExceptionThrowableIsCarriedAsAnException() {
        val failed = ArrayList<Exception>()
        guard("iso", { failed += it }) { throw OutOfMemoryError() }
        val e = failed.single() as SourceFault
        assertEquals("iso", e.source)
        assertTrue(e.cause is OutOfMemoryError)
    }

    @Test fun aThrowingFailurePathNeverEscapes() {
        guard("mic", { throw RuntimeException("restart blew up") }) { throw IllegalStateException() }
        assertEquals(listOf("source mic failed: IllegalStateException", "source mic.onFail failed: RuntimeException"), lines)
    }

    @Test fun aHealthyBlockReturnsItsValue() {
        assertEquals(7, guard("video-encoder", { error("not called") }) { 7 })
        assertTrue(lines.isEmpty())
    }

    @Test fun anInjectedFaultFiresOnceAtItsPointOnly() {
        Faults.inject = "audio-encoder"
        val failed = ArrayList<String>()
        // Another source is untouched by the injection meant for the audio encoder.
        assertEquals(1, guard("camera", { failed += "camera" }) { 1 })
        assertNull(guard("audio-encoder", { failed += "audio" }) { 2 })
        // Once: the next pass runs normally (the restarted source comes back).
        assertEquals(3, guard("audio-encoder", { failed += "audio-again" }) { 3 })
        assertEquals(listOf("audio"), failed)
        assertEquals(listOf("source audio-encoder failed: InjectedFault"), lines)
    }
}
