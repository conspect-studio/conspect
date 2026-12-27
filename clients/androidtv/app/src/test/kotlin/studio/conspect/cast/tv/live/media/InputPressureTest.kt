package studio.conspect.cast.tv.live.media

import org.junit.Assert.*
import org.junit.Test

class InputPressureTest {
    @Test fun separatesLateSourceFromCodecStallAndRefusal() {
        val notes = mutableListOf<String>()
        val trace = InputPressure { notes.add(it) }
        trace.arrived(0, 0); trace.finish(1_000, true)
        assertTrue(notes.isEmpty())
        trace.arrived(120_000_000, 33_333); trace.finish(120_001_000, true)
        assertTrue(notes.single().contains("arrival_us=120000 pts_delta_us=33333 admission_us=1"))
        trace.arrived(130_000_000, 66_666); trace.finish(230_000_000, false)
        assertTrue(notes.last().contains("queued=false arrival_us=10000 pts_delta_us=33333 admission_us=100000"))
        repeat(100) { trace.arrived(300_000_000, 0); trace.finish(400_000_000, true) }
        assertEquals(24, notes.size)
    }
}
