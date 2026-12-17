package studio.conspect.cast.tv.link

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TvInputTest {
    private val ok = 23 // DPAD_CENTER

    @Test fun dpadTableMatchesSpec() {
        for (k in Dpad.values()) assertEquals(if (k == Dpad.DOWN) TvFocus.REJECT else TvFocus.REVIEW, TvNav.move(TvFocus.REVIEW, k))
        assertEquals(TvFocus.REVIEW, TvNav.move(TvFocus.REJECT, Dpad.UP))
        assertEquals(TvFocus.ACCEPT, TvNav.move(TvFocus.REJECT, Dpad.RIGHT))
        assertEquals(TvFocus.REJECT, TvNav.move(TvFocus.REJECT, Dpad.DOWN))
        assertEquals(TvFocus.REJECT, TvNav.move(TvFocus.REJECT, Dpad.LEFT))
        assertEquals(TvFocus.REJECT, TvNav.move(TvFocus.ACCEPT, Dpad.LEFT))
        assertEquals(TvFocus.REVIEW, TvNav.move(TvFocus.ACCEPT, Dpad.UP))
        assertEquals(TvFocus.ACCEPT, TvNav.move(TvFocus.ACCEPT, Dpad.DOWN))
        assertEquals(TvFocus.ACCEPT, TvNav.move(TvFocus.ACCEPT, Dpad.RIGHT))
    }

    @Test fun disabledAcceptIsUnreachable() {
        assertEquals(TvFocus.REJECT, TvNav.move(TvFocus.REJECT, Dpad.RIGHT, acceptEnabled = false))
    }

    @Test fun acceptNeedsFreshDownAfterOneSecondAndMatchingDeviceAndKey() {
        val g = PressGuard(1000)
        g.onFocus(0); g.onKeyDown(1000, false, 1, ok)
        assertTrue(g.onKeyUp(1, ok)); assertFalse(g.onKeyUp(1, ok))
    }

    @Test fun otherDeviceOrOtherKeyUpDoesNotFire() {
        val g = PressGuard(1000)
        g.onFocus(0); g.onKeyDown(1500, false, 1, ok); assertFalse(g.onKeyUp(2, ok))
        g.onFocus(0); g.onKeyDown(1500, false, 1, ok); assertFalse(g.onKeyUp(1, 66))
    }

    @Test fun earlyDownRepeatPreHeldAndFocusLossCancel() {
        val g = PressGuard(1000)
        g.onFocus(0); g.onKeyDown(999, false, 1, ok); assertFalse(g.onKeyUp(1, ok))
        g.onFocus(0); g.onKeyDown(1500, true, 1, ok); assertFalse(g.onKeyUp(1, ok))
        g.onFocus(0); assertFalse(g.onKeyUp(1, ok))
        g.onFocus(0); g.onKeyDown(2000, false, 1, ok); g.onFocusLost(); assertFalse(g.onKeyUp(1, ok))
        g.onKeyDown(5000, false, 1, ok); assertFalse(g.onKeyUp(1, ok))
    }

    @Test fun repeatDuringAnOpenPressCancelsIt() {
        val g = PressGuard(1000)
        g.onFocus(0); g.onKeyDown(1500, false, 1, ok); g.onKeyDown(1600, true, 1, ok)
        assertFalse(g.onKeyUp(1, ok))
    }

    @Test fun cancelDropsAnOpenPress() {
        val g = PressGuard(1000)
        g.onFocus(0); g.onKeyDown(1500, false, 1, ok); g.cancel(); assertFalse(g.onKeyUp(1, ok))
    }
}
