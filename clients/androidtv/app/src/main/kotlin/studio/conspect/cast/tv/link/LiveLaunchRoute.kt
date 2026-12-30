package studio.conspect.cast.tv.link

import studio.conspect.cast.tv.live.service.LiveService

/** Only explicit recovery actions alter the service; ordinary launch reveals an existing broadcast. */
internal enum class LiveLaunchRoute { EXISTING_BROADCAST, RESUME, SIGN_IN_RESUME }

internal fun liveLaunchRoute(action: String?): LiveLaunchRoute = when (action) {
    LiveService.ACTION_RESUME_TAP -> LiveLaunchRoute.RESUME
    LiveService.ACTION_SIGN_IN_RESUME -> LiveLaunchRoute.SIGN_IN_RESUME
    else -> LiveLaunchRoute.EXISTING_BROADCAST
}
