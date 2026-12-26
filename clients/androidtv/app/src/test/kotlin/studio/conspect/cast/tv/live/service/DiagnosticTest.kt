package studio.conspect.cast.tv.live.service

import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** Lead, run 51890651300: a diagnostic read after close threw on the camera thread and took the process down. */
class DiagnosticTest {
    private val lines = ArrayList<String>()
    private val before = DiagnosticFaults.sink
    init { DiagnosticFaults.sink = { lines += it } }
    @After fun restore() { DiagnosticFaults.sink = before }

    @Test fun aThrowingDiagnosticNeverEscapesAndIsLoggedOnce() {
        var after = 0
        repeat(3) {
            diagnostic("test-throw") { throw IllegalStateException("Image is already closed") }
            after++
        }
        assertEquals(3, after)
        assertEquals(listOf("diagnostic test-throw failed: IllegalStateException"), lines)
    }

    @Test fun errorsAreSwallowedToo() {
        diagnostic("test-error") { throw StackOverflowError() }
        assertTrue(lines.single().startsWith("diagnostic test-error failed: StackOverflowError"))
    }

    @Test fun aWorkingDiagnosticRuns() {
        var ran = false
        diagnostic("test-ok") { ran = true }
        assertTrue(ran)
        assertTrue(lines.isEmpty())
    }
}
