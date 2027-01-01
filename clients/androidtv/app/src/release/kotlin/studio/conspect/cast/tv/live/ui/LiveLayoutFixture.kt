package studio.conspect.cast.tv.live.ui

import studio.conspect.cast.tv.live.service.LiveIntent

internal interface LiveLayoutFixture {
    val facts: ScreenFacts
    val active: LiveIntent?
}

internal object LiveLayoutFixtures {
    val current: LiveLayoutFixture? get() = null
}
