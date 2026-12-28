package studio.conspect.cast.tv.live.ui

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class AccountCallbacksTest {
    @Test fun redirectSupersedesStartupAndLogoutInvalidatesEveryScreen() {
        var epoch = 0L
        val first = AccountCallbacks { epoch }
        val second = AccountCallbacks { epoch }
        val startup = first.begin()
        val redirect = first.begin()
        val connect = second.begin()
        assertFalse(first.accepts(startup))
        assertTrue(first.accepts(redirect))
        epoch++
        assertFalse(first.accepts(redirect))
        assertFalse(second.accepts(connect))
        assertTrue(second.accepts(second.begin()))
    }
}
