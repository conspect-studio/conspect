package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import studio.conspect.cast.tv.live.media.IsoFormat

/** #1070: the high-resolution ISO format follows what the device guarantees, and says so truly. */
class IsoFormatTest {
    private val all = setOf(3840 to 2160, 1920 to 1080, 1280 to 720)

    @Test fun aFullDeviceWithHardwareHevcRecords4kHevcAt45() {
        val f = IsoFormat.choose(all, { _, _ -> true }, { _, _, _, _ -> 100_000_000 })!!
        assertEquals(IsoFormat(3840, 2160, 30, true, 45_000_000), f)
        assertEquals("4K HEVC · 45 Mb/s", f.label)
    }

    @Test fun noHevcFallsBackToAvcAt60() {
        val f = IsoFormat.choose(all, { _, _ -> true }, { hevc, _, _, _ -> if (hevc) null else 100_000_000 })!!
        assertEquals("4K H.264 · 60 Mb/s", f.label)
    }

    @Test fun aLimitedDeviceWhoseSessionRefuses4kGets1080p() {
        val f = IsoFormat.choose(all, { _, h -> h <= 1080 }, { _, _, _, _ -> 100_000_000 })!!
        assertEquals("1080p HEVC · 16 Mb/s", f.label)
    }

    @Test fun anEncoderCappedBelowTheBoardRateShowsItsTrueRate() {
        val f = IsoFormat.choose(all, { _, _ -> true }, { _, _, _, _ -> 40_000_000 })!!
        assertEquals("4K HEVC · 40 Mb/s", f.label)
    }

    @Test fun aCameraWithout4kOrAnEncoderThatCannotRunTwiceStepsDown() {
        assertEquals("1080p H.264 · 20 Mb/s", IsoFormat.choose(setOf(1920 to 1080, 1280 to 720), { _, _ -> true },
            { hevc, _, _, _ -> if (hevc) null else 50_000_000 })!!.label)
        assertEquals("720p H.264 · 8 Mb/s", IsoFormat.choose(all, { _, _ -> true },
            { hevc, _, h, _ -> if (hevc || h > 720) null else 50_000_000 })!!.label)
        assertNull(IsoFormat.choose(all, { _, _ -> false }, { _, _, _, _ -> 1 }))
    }

    @Test fun freeTimeFollowsTheChosenRate() {
        val f = IsoFormat(3840, 2160, 30, true, 45_000_000)
        assertEquals("26 min", IsoFormat.freeTime(10_000_000_000, f))
        assertEquals("7 h 56 min", IsoFormat.freeTime(64_000_000_000, IsoFormat(1920, 1080, 30, true, 16_000_000)))
    }
}
