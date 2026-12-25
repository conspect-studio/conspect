package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

class MicLevelTest {
    private fun block(peak: Int) = ShortArray(1024) { if (it == 10) peak.toShort() else 0 }

    @Test fun silenceIsEmptyFullScaleIsFullAndTheScaleIsInDb() {
        assertEquals(0, MicLevel.of(ShortArray(1024)))
        assertEquals(8, MicLevel.of(block(32767)))
        assertEquals(7, MicLevel.of(block(16384)))   // -6 dBFS
        assertEquals(4, MicLevel.of(block(1036)))     // -30 dBFS: speech at a normal distance sits mid-meter
        assertEquals(0, MicLevel.of(block(40)))       // -58 dBFS: below the meter
        assertEquals(8, MicLevel.of(ShortArray(4) { Short.MIN_VALUE }))
    }
}
