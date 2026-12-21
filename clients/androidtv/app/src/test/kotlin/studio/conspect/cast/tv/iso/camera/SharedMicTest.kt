package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.iso.beginIsoHandoff

class SharedMicTest {
    private var denied: IsoReason? = null
    private val mic = MicBuffer(withIso = true) { denied }.apply { check(start()) }
    private val out = ShortArray(960)

    @Test fun onlyConfirmedReleaseAfterTerminalQueueOverflowCanWaitForWriterFailure() {
        for (initialLive in listOf(true, false)) {
            val buffer = MicBuffer(withIso = true, withLive = initialLive) { null }
            assertTrue(buffer.start())
            if (initialLive) buffer.stopLive()
            repeat(64) { assertTrue(buffer.offer(out, 960)) }
            assertFalse(buffer.offer(out, 960))
            assertEquals(IsoReason.ERROR, buffer.reason)
            assertEquals(IsoReason.ERROR, buffer.isoReason)
            assertNull(buffer.pollIso(out))
            assertFalse(buffer.liveAllowed())
            assertTrue(buffer.releasedAfterOverflow(IsoReason.ERROR, true))
            assertFalse(buffer.releasedAfterOverflow(IsoReason.ERROR, false))
            assertFalse(buffer.releasedAfterOverflow(IsoReason.PERMISSION_LOST, true))
        }
    }

    @Test fun unrelatedSensorErrorIsNotAnIsolatedWriterFailure() {
        mic.stopLive()
        mic.stop(IsoReason.ERROR)
        assertEquals(IsoReason.ERROR, mic.isoReason)
        assertFalse(mic.releasedAfterOverflow(IsoReason.ERROR, true))
        val shared = MicBuffer(withIso = true) { null }
        assertTrue(shared.start())
        repeat(65) { assertTrue(shared.offer(out, 960)) }
        assertTrue(shared.liveAllowed())
        shared.stop(IsoReason.ERROR)
        assertFalse(shared.releasedAfterOverflow(IsoReason.ERROR, true))
    }

    @Test fun handoffAfterMicRevocationSealsOnlyRecordingAndKeepsVideo() {
        mic.offer(shortArrayOf(12), 1)
        mic.stopLive()
        var replacements = 0
        assertTrue(beginIsoHandoff(true, mic.liveAllowed(), { replacements++; true }, { error("video still needed") }))
        assertEquals(1, replacements)
        assertEquals(1L, mic.sealIso())
        assertEquals(MicChunk(0, 1), mic.pollIso(out))
        assertNull(mic.poll(out))
        assertEquals(IsoReason.STOPPED, mic.reason)
    }

    @Test fun handoffAfterVideoLossClosesCameraWithoutRestartingItOrStoppingMic() {
        mic.offer(shortArrayOf(3), 1)
        var closes = 0
        assertTrue(beginIsoHandoff(false, mic.liveAllowed(), { error("no active video") }, { closes++ }))
        assertEquals(1, closes)
        assertEquals(1L, mic.sealIso())
        mic.stopIso()
        assertTrue(mic.offer(shortArrayOf(4), 1))
        assertEquals(MicChunk(1, 1), mic.poll(out))
    }

    @Test fun rejectedReplacementAndNoRemainingConsumerNeverImplicitlyCloseCamera() {
        assertFalse(beginIsoHandoff(true, true, { false }, { error("no fallback") }))
        assertFalse(beginIsoHandoff(false, false, { error("not active") }, { error("ordinary stop required") }))
    }

    @Test fun noImplicitIsoOrLaterAttachment() {
        val single = MicBuffer { null }
        assertTrue(single.start())
        assertTrue(single.offer(shortArrayOf(1), 1))
        assertNull(single.pollIso(out))
        assertFalse(single.isoAllowed())
        single.stopLive()
        assertEquals(IsoReason.STOPPED, single.reason)
    }

    @Test fun stalledLiveDoesNotSkipIsoOrAlterItsSamples() {
        for (i in 1..20) assertTrue(mic.offer(shortArrayOf(i.toShort(), 42), 2))
        assertEquals(MicChunk(38, 2), mic.poll(out))
        assertEquals(20, out[0].toInt())
        for (i in 1..20) {
            assertEquals(MicChunk((i - 1) * 2L, 2), mic.pollIso(out))
            assertEquals(i, out[0].toInt())
            assertEquals(42, out[1].toInt())
            assertEquals(0, out[2].toInt())
        }
        assertNull(mic.pollIso(out))
    }

    @Test fun liveStopPurgesLiveOnlyThenIsoStopEndsDevice() {
        mic.offer(shortArrayOf(4), 1)
        mic.stopLive()
        assertFalse(mic.liveAllowed())
        assertNull(mic.poll(out))
        assertTrue(mic.offer(shortArrayOf(7), 1))
        assertEquals(MicChunk(0, 1), mic.pollIso(out))
        assertEquals(MicChunk(1, 1), mic.pollIso(out))
        assertNull(mic.poll(out))
        mic.stopIso()
        assertEquals(IsoReason.STOPPED, mic.reason)
    }

    @Test fun isoStopDoesNotEndLiveOrRetainPendingAudio() {
        mic.offer(shortArrayOf(5), 1)
        mic.stopIso()
        assertNull(mic.pollIso(out))
        assertFalse(mic.isoAllowed())
        assertTrue(mic.offer(shortArrayOf(6), 1))
        assertEquals(MicChunk(1, 1), mic.poll(out))
        mic.stopLive()
        assertEquals(IsoReason.STOPPED, mic.reason)
    }

    @Test fun slowIsoFailsExplicitlyWithoutBlockingOrEndingLive() {
        repeat(1000) { assertTrue(mic.offer(out, 960)) }
        assertEquals(IsoReason.ERROR, mic.isoReason)
        assertNull(mic.pollIso(out))
        assertEquals(MicChunk(999L * 960, 960), mic.poll(out))
        mic.stopIso()
        assertEquals(IsoReason.ERROR, mic.isoReason)
        mic.stopLive()
        assertEquals(IsoReason.STOPPED, mic.reason)
    }

    @Test fun grantLossAndOverflowWhenOnlyIsoRemainsAreTerminal() {
        mic.offer(out, 960)
        denied = IsoReason.PERMISSION_LOST
        assertNull(mic.pollIso(out))
        denied = null
        assertNull(mic.poll(out))
        assertEquals(IsoReason.PERMISSION_LOST, mic.isoReason)
        val other = MicBuffer(withIso = true) { null }
        assertTrue(other.start())
        other.stopLive()
        repeat(1000) { other.offer(out, 960) }
        assertEquals(IsoReason.ERROR, other.reason)
    }
}
