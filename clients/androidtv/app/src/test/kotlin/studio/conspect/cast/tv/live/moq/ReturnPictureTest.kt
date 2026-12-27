package studio.conspect.cast.tv.live.moq

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ReturnPictureTest {
    @Test fun lateAttachAndReplacementWaitForKeyframes() {
        val first = Any()
        val second = Any()
        assertFalse(pictureReady(null, null, true))
        assertFalse(pictureReady(null, first, false))
        assertTrue(pictureReady(null, first, true))
        assertTrue(pictureReady(first, first, false))
        assertFalse(pictureReady(first, null, true))
        assertFalse(pictureReady(first, second, false))
        assertTrue(pictureReady(first, second, true))
    }
}
