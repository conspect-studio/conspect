package studio.conspect.cast.tv.live

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import studio.conspect.cast.tv.live.media.AnnexBPacketizer
import studio.conspect.cast.tv.live.media.Avc1
import studio.conspect.cast.tv.live.media.Avc1Config
import studio.conspect.cast.tv.live.media.Avc1Gate
import studio.conspect.cast.tv.live.media.Avc1Gate.Frame
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.service.DeviceStep
import studio.conspect.cast.tv.live.service.LiveRig
import studio.conspect.cast.tv.live.session.VideoFormat

class Avc1TrackTest {
    private val full = LiveVideoConfig(1280, 720, 30, 2_500_000)
    private val small = LiveRig.deviceConfig(full, DeviceStep.LOWER_RESOLUTION)
    private val start = byteArrayOf(0, 0, 0, 1)
    private val sps = byteArrayOf(0x67, 0x42, 0x40, 0x1f, 1)
    private val pps = byteArrayOf(0x68, 1)
    private val idr = start + byteArrayOf(0x65, 2)

    @Test fun pinnedTrackKeepsItsInitialSizeAcrossPressureAndRecoveryButFollowsBitrate() {
        for (initial in listOf(full, small)) {
            for (step in DeviceStep.entries + DeviceStep.FULL) {
                val target = LiveRig.deviceConfig(full, step)
                assertEquals(initial.copy(bitrateBps = target.bitrateBps), LiveRig.pinnedConfig(initial, target))
                assertEquals(target, LiveRig.pinnedConfig(null, target)) // AVC3 still scales
            }
        }
    }

    @Test fun bothExistingAndLateReceiversGetOnlyUnitsThatMatchTheAnnouncedDescription() {
        val packetizer = AnnexBPacketizer()
        packetizer.config(start + sps + start + pps)
        val config = Avc1Config(small.width, small.height, checkNotNull(packetizer.avcC()))
        val track = Avc1Gate(config)
        val catalog = MoqPublisher.videoInit(VideoFormat.AVC1, config.avcC, config.width to config.height)
        assertEquals(small.width, catalog.hint!!.coded!!.width.toInt())
        assertEquals(small.height, catalog.hint!!.coded!!.height.toInt())
        assertArrayEquals(Avc1.avcC(sps, pps), catalog.data)
        assertEquals(Frame.WAIT_KEY, track.frame(config, false))
        val first = checkNotNull(packetizer.frame(idr))
        packetizer.sent(first)
        assertEquals(Frame.KEY, track.frame(config, first.keyframe))
        assertEquals(Frame.DELTA, track.frame(config, false))

        // An inline PPS can change even if the encoder dimensions did not. Check it before stripping the sets.
        val changed = checkNotNull(packetizer.frame(start + byteArrayOf(0x68, 2) + idr))
        val updated = Avc1Config(small.width, small.height, checkNotNull(packetizer.avcC()))
        assertEquals(Frame.INCOMPATIBLE, track.frame(updated, changed.keyframe))
        assertEquals(Frame.INCOMPATIBLE, track.frame(updated, false))
        assertEquals(Frame.INCOMPATIBLE, track.frame(null, true))
        assertEquals(Frame.INCOMPATIBLE, track.frame(Avc1Config(full.width, full.height, catalog.data), true))
        assertEquals(Frame.WAIT_KEY, track.frame(config, false))
        assertEquals(Frame.KEY, track.frame(Avc1Config(small.width, small.height, catalog.data.copyOf()), true))
        assertArrayEquals(config.avcC, catalog.data)
        val newLeg = Avc1Gate(updated)
        assertEquals(Frame.WAIT_KEY, newLeg.frame(updated, false))
        assertEquals(Frame.KEY, newLeg.frame(updated, true))
        assertEquals(Frame.INCOMPATIBLE, newLeg.frame(config, true))
    }

    @Test fun ambiguousParameterSetsCannotBeDescribedByTheSinglePairCatalog() {
        val p = AnnexBPacketizer()
        p.config(start + sps + start + sps + start + pps)
        assertNull(p.avcC())
    }

    @Test fun staleEngineReceiptCannotClaimVideoOnlyIsStillSendingWhenBlocked() {
        assertEquals(false, MoqPublisher.sendingMedia(receiving = true, blocked = true, audio = false))
        assertEquals(true, MoqPublisher.sendingMedia(receiving = true, blocked = true, audio = true))
        assertEquals(false, MoqPublisher.sendingMedia(receiving = false, blocked = true, audio = true))
    }
}
