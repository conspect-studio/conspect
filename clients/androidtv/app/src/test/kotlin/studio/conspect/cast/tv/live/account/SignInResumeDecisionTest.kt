package studio.conspect.cast.tv.live.account

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SignInResumeDecisionTest {
    @Test fun onlyResumeSignInNotifiesTheHeldBroadcast() {
        assertTrue(shouldNotifyLiveResume(resume = true))
        assertFalse(shouldNotifyLiveResume(resume = false))
    }
}
