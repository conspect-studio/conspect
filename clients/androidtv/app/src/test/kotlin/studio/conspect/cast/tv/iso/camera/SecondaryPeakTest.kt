package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test

class SecondaryPeakTest {
    @Test fun liveOnlyHasMeasuredSilenceAndPeakWithoutIsoOrConsumingPcm() {
        val buffer = MicBuffer(elapsed = { 11L }) { null }
        assertTrue(buffer.start())
        assertNull(buffer.livePeak(1))
        assertTrue(buffer.offer(shortArrayOf(0, Short.MIN_VALUE), 1, 10))
        assertEquals(0, buffer.livePeak(10))
        assertTrue(buffer.offer(shortArrayOf(Short.MIN_VALUE), 1, 11))
        assertEquals(32768, buffer.livePeak(11))
        assertNull(buffer.isoPeak(11))
        val pcm = ShortArray(960)
        assertEquals(1, buffer.poll(pcm)?.count)
        assertEquals(Short.MIN_VALUE, pcm[0])
        assertTrue(buffer.offer(shortArrayOf(2), 1, 209))
        assertEquals(32768, buffer.livePeak(209))
        assertTrue(buffer.offer(shortArrayOf(3), 1, 210))
        assertEquals(3, buffer.livePeak(1210))
        assertNull(buffer.livePeak(1211))
    }

    @Test fun stopAndSealAffectOnlyTheirOwnMeter() {
        for (liveFirst in listOf(true, false)) {
            val buffer = MicBuffer(withIso = true) { null }
            assertTrue(buffer.start())
            assertTrue(buffer.offer(shortArrayOf(75), 1, 10))
            assertEquals(75, buffer.isoPeak(10))
            assertEquals(75, buffer.livePeak(10))
            if (liveFirst) buffer.stopLive() else assertEquals(1L, buffer.sealIso())
            assertTrue(buffer.offer(shortArrayOf(-120), 1, 11))
            assertEquals(if (liveFirst) 120 else null, buffer.isoPeak(11))
            assertEquals(if (liveFirst) null else 120, buffer.livePeak(11))
            buffer.stop(IsoReason.FOREGROUND_LOST)
            assertNull(buffer.livePeak(11))
            assertNull(buffer.isoPeak(11))
        }
    }

    @Test fun noSecondaryReadingWithoutSelectionOrAfterPermissionLoss() {
        var denied: IsoReason? = null
        for (selected in listOf(false, true)) {
            val buffer = MicBuffer(withIso = true, withLive = selected) { denied }
            assertTrue(buffer.start())
            assertTrue(buffer.offer(shortArrayOf(42), 1, 100))
            assertEquals(if (selected) 42 else null, buffer.livePeak(100))
            assertNull(buffer.livePeak(99))
            denied = IsoReason.PERMISSION_LOST
            assertNull(buffer.livePeak(100))
            denied = null
            assertNull(buffer.livePeak(100))
            assertNull(buffer.isoPeak(100))
        }
    }
}
