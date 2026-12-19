package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test

class MicBufferTest {
    private var denied: IsoReason? = null
    private val buffer = MicBuffer { denied }
    private val out = ShortArray(960)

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
