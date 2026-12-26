package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Test
import studio.conspect.cast.tv.live.service.captureSize

/** Run 51856589238: the emulator camera lists no 640x360 YUV stream, and the live camera sent no frame. */
class CaptureSizeTest {
    private val emulator = listOf(1920 to 1080, 1280 to 720, 640 to 480, 352 to 288, 320 to 240, 176 to 144)

    @Test fun aListedSizeIsUsedAsIs() = assertEquals(1280 to 720, captureSize(emulator, 1280, 720))
    @Test fun anUnlistedSizeTakesTheSmallestLargerOfTheSameAspect() = assertEquals(1280 to 720, captureSize(emulator, 640, 360))
    @Test fun noSameAspectTakesTheSmallestLarger() = assertEquals(640 to 480, captureSize(listOf(1600 to 1200, 640 to 480), 600, 400))
    @Test fun nothingLargeEnoughTakesTheLargest() = assertEquals(1920 to 1080, captureSize(emulator, 3840, 2160))
    @Test fun nothingListedKeepsTheRequest() = assertEquals(640 to 360, captureSize(emptyList(), 640, 360))
}
