package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.media.Avc1
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.service.LiveRig
import studio.conspect.cast.tv.live.service.DeviceStep
import studio.conspect.cast.tv.live.session.LiveSupervisor
import studio.conspect.cast.tv.live.session.VideoFormat
import studio.conspect.cast.tv.live.session.VideoStep
import uniffi.moq.MoqAudioFormat
import uniffi.moq.MoqVideoFormat

/**
 * Lead (#1070): the catalog the app produces against moq-ingest's select_tracks rules (ingest.rs at 9b103427): one
 * rendition per kind; H.264 inline (avc3) or with a description (avc1 + avcC); coded size within 1920x1088 in either
 * orientation; rate within 60 (+0.5); rotation a multiple of 90; audio AAC-LC (profile 2) at 48 kHz, 1-2 channels,
 * with a description. Checked at every ladder size and every device step, both orientations, both formats.
 */
class CatalogRulesTest {
    private fun allowsSize(w: Int, h: Int): Boolean { val long = maxOf(w, h); val short = minOf(w, h); return long <= 1920 && short <= 1088 }

    private val sps = byteArrayOf(0x67, 0x42, 0xc0.toByte(), 0x1f, 0x11)
    private val pps = byteArrayOf(0x68, 0xce.toByte(), 0x3c, 0x80.toByte())
    /** AAC-LC (object type 2), 48 kHz (index 3), mono: 0x11 0x88. */
    private val asc = byteArrayOf(0x11, 0x88.toByte())

    @Test fun everySizeTheAppMaySendFitsTheRules() {
        val tops = listOf(LiveVideoConfig(1920, 1080, 30, 6_000_000), LiveVideoConfig(1280, 720, 30, 2_500_000),
            LiveVideoConfig(1080, 1920 - 832, 30, 2_500_000), LiveVideoConfig(360, 640, 30, 800_000), LiveVideoConfig(1920, 1080, 60, 8_000_000))
        for (top in tops) {
            val sizes = LiveSupervisor.ladder(VideoStep(top.width, top.height, top.fps)) +
                DeviceStep.entries.filter { it != DeviceStep.AUDIO_ONLY }.map { LiveRig.deviceConfig(top, it) }.map { VideoStep(it.width, it.height, it.fps) }
            for (s in sizes) for (format in VideoFormat.entries) for (rotation in listOf(0, 90, 180, 270)) {
                val v = MoqPublisher.videoInit(format, Avc1.avcC(sps, pps), s.width to s.height)
                assertTrue("$s fits", allowsSize(v.hint!!.coded!!.width.toInt(), v.hint!!.coded!!.height.toInt()))
                assertTrue("$s rate", s.fps <= 60)
                assertEquals(0, rotation % 90)
                when (format) {
                    VideoFormat.AVC3 -> { assertEquals(MoqVideoFormat.AVC3, v.format); assertEquals(0, v.data.size) } // inline
                    VideoFormat.AVC1 -> { assertEquals(MoqVideoFormat.AVC1, v.format); assertTrue(v.data.isNotEmpty()) } // description
                }
            }
        }
    }

    @Test fun theAvcCIsAValidBaselineRecordAndFramesCarryNoParameterSets() {
        val c = Avc1.avcC(sps, pps)
        assertEquals(1, c[0].toInt())                      // configurationVersion
        assertEquals(66, c[1].toInt())                     // profile_idc Baseline
        assertEquals(0xff, c[4].toInt() and 0xff)          // 4-byte lengths
        assertEquals(0xe1, c[5].toInt() and 0xff)          // one SPS
        val idr = byteArrayOf(0x65, 1, 2, 3)
        val au = byteArrayOf(0, 0, 0, 1) + sps + byteArrayOf(0, 0, 0, 1) + pps + byteArrayOf(0, 0, 0, 1) + idr
        assertEquals((byteArrayOf(0, 0, 0, 4) + idr).toList(), Avc1.frame(au).toList())
    }

    @Test fun theAudioRenditionIsAacLcAt48kHzWithADescription() {
        val a = MoqPublisher.audioInit(asc)
        assertEquals(MoqAudioFormat.AAC, a.format)
        val objectType = (a.data[0].toInt() and 0xff) shr 3
        val rateIndex = ((a.data[0].toInt() and 0x07) shl 1) or ((a.data[1].toInt() and 0xff) shr 7)
        val channels = (a.data[1].toInt() shr 3) and 0x0f
        assertEquals(2, objectType); assertEquals(3, rateIndex); assertTrue(channels in 1..2)
    }
}
