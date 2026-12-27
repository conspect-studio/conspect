package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class InputPressureTest {
    @Test fun interleavedSamplesAreEmittedOnlyOnRetirement() {
        val trace = InputPressure()
        val first = trace.arrived(0, 0)
        val second = trace.arrived(90_000_000, 33_333)
        trace.finish(second, 91_000_000, true)
        trace.finish(first, 120_000_000, false)
        val lines = mutableListOf<String>()
        trace.flush(200_000_000) { lines.add(it); error("sink failed") }
        trace.flush(200_000_000) { fail("flushed twice") }
        assertEquals(listOf(
            "input_pressure n=2 queued=true age_us=110000 post_fanout_ingress_delta_us=90000 pts_delta_us=33333 admission_us=1000",
            "input_pressure n=1 queued=false age_us=200000 post_fanout_ingress_delta_us=0 pts_delta_us=0 admission_us=120000",
        ), lines)
    }

    @Test fun fixedOfferAndEventBudgetsDoNotGrow() {
        val trace = InputPressure()
        val slots = List(4) { trace.arrived(0, 0) }
        assertEquals(-1, trace.arrived(0, 0))
        slots.forEach { trace.finish(it, 0, false, observe = false) }
        repeat(100) { trace.finish(trace.arrived(0, 0), 100_000_000, false) }
        assertEquals(-1, trace.arrived(0, 0))
        val lines = mutableListOf<String>()
        trace.flush(200_000_000, lines::add)
        assertEquals(24, lines.size)
    }
}
