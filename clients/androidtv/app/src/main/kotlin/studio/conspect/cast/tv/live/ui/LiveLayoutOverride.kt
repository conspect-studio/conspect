package studio.conspect.cast.tv.live.ui

import studio.conspect.cast.tv.live.service.LiveIntent

internal interface LiveLayoutOverride {
    val facts: ScreenFacts
    val active: LiveIntent?
}
