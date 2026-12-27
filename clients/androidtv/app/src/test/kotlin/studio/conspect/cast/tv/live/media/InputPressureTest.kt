package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class InputPressureTest {
    @Test fun interleavedOffersAndBrokenLoggerCannotCorruptAdmission() {
        val notes = mutableListOf<String>()
        val trace = InputPressure { notes.add(it); error("sink failed") }
        val first = trace.arrived(0, 0)!!
        val second = trace.arrived(90_000_000, 33_333)!!
        second.finish(91_000_000, true)
        first.finish(120_000_000, false)
        assertTrue(notes.last().contains("n=1 queued=false arrival_us=0 pts_delta_us=0 admission_us=120000"))
    }

    @Test fun separatesLateSourceFromCodecStallAndRefusal() {
        val notes = mutableListOf<String>()
        val trace = InputPressure { notes.add(it) }
        trace.arrived(0, 0)?.finish(1_000, true)
        assertTrue(notes.isEmpty())
        trace.arrived(120_000_000, 33_333)?.finish(120_001_000, true)
        assertTrue(notes.single().contains("arrival_us=120000 pts_delta_us=33333 admission_us=1"))
        trace.arrived(130_000_000, 66_666)?.finish(230_000_000, false)
        assertTrue(notes.last().contains("queued=false arrival_us=10000 pts_delta_us=33333 admission_us=100000"))
        repeat(100) { trace.arrived(300_000_000, 0)?.finish(400_000_000, true) }
        assertEquals(24, notes.size)
    }
}
