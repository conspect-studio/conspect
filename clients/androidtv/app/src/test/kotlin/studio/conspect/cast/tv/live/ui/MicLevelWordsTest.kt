package studio.conspect.cast.tv.live.ui

import org.junit.Assert.assertEquals
import org.junit.Test

class MicLevelWordsTest {
    /** Run 775f24d0: a per-step spoken level changed the description 10 times a second; only four words exist now. */
    @Test fun eightStepsGiveFourWords() {
        assertEquals(listOf("silent", "low", "low", "good", "good", "good", "high", "high", "high"),
            (0..8).map { MicLevelWords.coarse(it, 8) })
    }
}
