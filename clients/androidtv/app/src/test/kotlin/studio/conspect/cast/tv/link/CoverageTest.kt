package studio.conspect.cast.tv.link

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class CoverageTest {
    private val row = ReviewItem(ReviewKind.INSTANCE, "i")

    @Test fun rowTallerThanViewportNeedsGapFreeSpans() {
        val c = Coverage()
        c.observe(row, 1000, 0, 400); assertFalse(c.isRead(row))
        c.observe(row, 1000, 700, 1100); assertFalse(c.isRead(row)) // 400..700 skipped
        c.observe(row, 1000, 300, 750); assertTrue(c.isRead(row))
    }

    @Test fun halfViewportScrollStepsCoverEverything() {
        val c = Coverage(); var y = 0
        while (y < 1000) { c.observe(row, 1000, y, y + 400); y += 200 }
        assertTrue(c.isRead(row))
    }

    @Test fun partialTopOrBottomIsNotRead() {
        val c = Coverage()
        c.observe(row, 500, 10, 500); assertFalse(c.isRead(row))
        val d = Coverage(); d.observe(row, 500, 0, 490); assertFalse(d.isRead(row))
    }

    @Test fun heightChangeAndResetDiscardEvidence() {
        val c = Coverage(); c.observe(row, 500, 0, 500); assertTrue(c.isRead(row))
        c.observe(row, 800, 0, 100); assertFalse(c.isRead(row))
        c.observe(row, 800, 0, 800); c.reset(); assertFalse(c.isRead(row))
    }
}
