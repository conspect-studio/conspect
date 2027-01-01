package studio.conspect.cast.tv.live.ui

import studio.conspect.cast.tv.live.service.LiveIntent

internal data class LiveLayoutFixture(val facts: ScreenFacts, val active: LiveIntent? = null)

/** Instrumentation installs this in-process on the main thread. No Intent extra enables it. */
internal object LiveLayoutFixtures {
    var current: LiveLayoutFixture? = null
}
