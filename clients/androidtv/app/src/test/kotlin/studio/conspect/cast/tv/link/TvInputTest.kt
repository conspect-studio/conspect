package studio.conspect.cast.tv.link

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TvInputTest {
    @Test fun dpadTableMatchesSpec() {
        for (k in Dpad.values()) {
            val review = TvNav.move(TvFocus.REVIEW, k)
            assertEquals(if (k == Dpad.DOWN) TvFocus.REJECT else TvFocus.REVIEW, review)
        }
        assertEquals(TvFocus.REVIEW, TvNav.move(TvFocus.REJECT, Dpad.UP))
        assertEquals(TvFocus.ACCEPT, TvNav.move(TvFocus.REJECT, Dpad.RIGHT))
        assertEquals(TvFocus.REJECT, TvNav.move(TvFocus.REJECT, Dpad.DOWN))
        assertEquals(TvFocus.REJECT, TvNav.move(TvFocus.REJECT, Dpad.LEFT))
        assertEquals(TvFocus.REJECT, TvNav.move(TvFocus.ACCEPT, Dpad.LEFT))
        for (k in listOf(Dpad.UP, Dpad.DOWN, Dpad.RIGHT)) assertEquals(TvFocus.ACCEPT, TvNav.move(TvFocus.ACCEPT, k))
    }

    @Test fun acceptNeedsFreshDownAfterOneSecondAndMatchingUp() {
        val g = AcceptGuard()
        g.onFocus(0); g.onKeyDown(1000, repeat = false)
        assertTrue(g.onKeyUp()); assertFalse(g.onKeyUp())
    }

    @Test fun earlyDownRepeatPreHeldAndFocusLossCancel() {
        val g = AcceptGuard()
        g.onFocus(0); g.onKeyDown(999, false); assertFalse(g.onKeyUp())
        g.onFocus(0); g.onKeyDown(1500, true); assertFalse(g.onKeyUp())
        g.onFocus(0); assertFalse(g.onKeyUp()) // held before focus: only an up arrives
        g.onFocus(0); g.onKeyDown(2000, false); g.onFocusLost(); assertFalse(g.onKeyUp())
        g.onKeyDown(5000, false); assertFalse(g.onKeyUp()) // no focus at all
    }
}
