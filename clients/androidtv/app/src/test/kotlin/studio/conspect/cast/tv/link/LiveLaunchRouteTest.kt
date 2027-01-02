package studio.conspect.cast.tv.link

import org.junit.Assert.assertEquals
import org.junit.Test
import studio.conspect.cast.tv.live.service.LiveService

class LiveLaunchRouteTest {
    @Test fun ordinaryLauncherAndNotificationActionsOnlyOpenExistingBroadcast() {
        assertEquals(LiveLaunchRoute.EXISTING_BROADCAST, liveLaunchRoute(null))
        assertEquals(LiveLaunchRoute.EXISTING_BROADCAST, liveLaunchRoute("other"))
    }

    @Test fun explicitRecoveryAndSignInActionsRemainDistinct() {
        assertEquals(LiveLaunchRoute.RESUME, liveLaunchRoute(LiveService.ACTION_RESUME_TAP))
        assertEquals(LiveLaunchRoute.SIGN_IN_RESUME, liveLaunchRoute(LiveService.ACTION_SIGN_IN_RESUME))
    }
}
