package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test

class MicBufferTest {
    private var denied: IsoReason? = null
    private val buffer = MicBuffer { denied }
    private val out = ShortArray(960)

    @Test fun isoPeakUsesOnlyAdmittedPrefixAndNeverConsumesEitherRoute() {
        val shared = MicBuffer(true, elapsed = { 10L }) { denied }
        assertTrue(shared.start())
        assertNull(shared.isoPeak(10))
        shared.offer(shortArrayOf(-250, 15, 32000), 2, 10)
        assertEquals(250, shared.isoPeak(10))
        assertEquals(MicChunk(0, 2), shared.poll(out))
        assertEquals(MicChunk(0, 2), shared.pollIso(out))
        shared.stopLive()
        shared.offer(shortArrayOf(Short.MIN_VALUE), 1, 50)
        assertEquals(32768, shared.isoPeak(50))
        shared.offer(shortArrayOf(0), 1, 60)
        assertEquals(32768, shared.isoPeak(60))
        shared.offer(shortArrayOf(0), 1, 260)
        assertEquals(0, shared.isoPeak(260))
        assertNull(shared.isoPeak(259))
        assertNull(shared.isoPeak(1261))
    }

    @Test fun isoPeakCannotLeakLiveOnlyOrPostSealSamples() {
        assertTrue(buffer.start())
        buffer.offer(shortArrayOf(99), 1, 10)
        assertNull(buffer.isoPeak(10))
        val shared = MicBuffer(true, elapsed = { 11L }) { denied }
        assertTrue(shared.start())
        shared.offer(shortArrayOf(-77), 1, 10)
        assertEquals(77, shared.isoPeak(10))
        assertEquals(1L, shared.sealIso())
        assertNull(shared.isoPeak(10))
        shared.offer(shortArrayOf(300), 1, 11)
        assertNull(shared.isoPeak(11))
        assertEquals(MicChunk(0, 1), shared.pollIso(out))
        assertEquals(MicChunk(1, 1), shared.poll(out))
    }

    @Test fun isoPeakIsPurgedOnOverflowOrAccessLoss() {
        for (overflow in listOf(false, true)) {
            val shared = MicBuffer(true) { denied }
            assertTrue(shared.start())
            shared.offer(shortArrayOf(42), 1, 10)
            assertEquals(42, shared.isoPeak(10))
            if (overflow) repeat(64) { shared.offer(shortArrayOf(43), 1, 11) }
            else denied = IsoReason.FOREGROUND_LOST
            assertNull(shared.isoPeak(11))
            denied = null
            assertNull(shared.isoPeak(11))
            assertEquals(overflow, shared.liveAllowed())
        }
    }

    @Test fun stalledLiveSlotExpiresWithoutDroppingOrRenumberingRecordingSamples() {
        var now = 10L
        val shared = MicBuffer(withIso = true, elapsed = { now }) { null }
        assertTrue(shared.start())
        shared.offer(shortArrayOf(11), 1)
        now += 1000
        assertEquals(MicChunk(0, 1), shared.poll(out))
        shared.offer(shortArrayOf(12, 13), 2)
        now += 1001
        assertNull(shared.poll(out))
        assertEquals(11, out.first().toInt())
        now -= 1
        assertNull(shared.poll(out))
        assertTrue(shared.liveAllowed())
        shared.offer(shortArrayOf(14), 1)
        assertEquals(MicChunk(3, 1), shared.poll(out))
        assertEquals(14, out.first().toInt())
        assertEquals(MicChunk(0, 1), shared.pollIso(out))
        assertEquals(MicChunk(1, 2), shared.pollIso(out))
        assertEquals(12, out[0].toInt())
        assertEquals(13, out[1].toInt())
        assertEquals(MicChunk(3, 1), shared.pollIso(out))
    }

    @Test fun clockRegressionPurgesLiveSlotAndDoesNotReplayOnRecovery() {
        var now = 99L
        val live = MicBuffer(elapsed = { now }) { null }
        assertTrue(live.start())
        live.offer(shortArrayOf(22), 1)
        now--
        assertNull(live.poll(out))
        now++
        assertNull(live.poll(out))
    }

    @Test fun defaultClosedAndLatestOnlyWithDiscontinuityVisible() {
        assertNull(buffer.poll(out))
        assertTrue(buffer.start())
        buffer.offer(ShortArray(960) { 1 }, 960)
        buffer.offer(shortArrayOf(2, 3), 2)
        assertEquals(MicChunk(960, 2), buffer.poll(out))
        assertEquals(2, out.first().toInt())
        assertEquals(0, out.last().toInt())
        assertNull(buffer.poll(out))
    }

    @Test fun revokedBetweenReadAndDeliveryCannotResumeOnPermissionReturn() {
        assertTrue(buffer.start())
        buffer.offer(shortArrayOf(2), 1)
        denied = IsoReason.PERMISSION_LOST
        assertNull(buffer.poll(out))
        denied = null
        assertFalse(buffer.start())
        assertFalse(buffer.offer(shortArrayOf(3), 1))
        assertNull(buffer.poll(out))
        assertEquals(IsoReason.PERMISSION_LOST, buffer.reason)
    }

    @Test fun backgroundOrStopBeforeOpeningIsTerminal() {
        denied = IsoReason.FOREGROUND_LOST
        assertFalse(buffer.start())
        denied = null
        buffer.stop(IsoReason.STOPPED)
        assertEquals(IsoReason.FOREGROUND_LOST, buffer.reason)
        assertFalse(buffer.start())
    }

    @Test fun stopErasesQueuedAudioAndRejectsLateRead() {
        assertTrue(buffer.start())
        buffer.offer(shortArrayOf(2), 1)
        buffer.stop(IsoReason.STOPPED)
        assertNull(buffer.poll(out))
        assertFalse(buffer.offer(shortArrayOf(3), 1))
        assertFalse(buffer.start())
    }
}
