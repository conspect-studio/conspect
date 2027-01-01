package studio.conspect.cast.tv.live.ui

import studio.conspect.cast.tv.live.service.LiveIntent

internal data class LiveLayoutFixture(
    override val facts: ScreenFacts,
    override val active: LiveIntent? = null,
) : LiveLayoutOverride

/** Instrumentation installs this in-process on the main thread. No Intent extra enables it. */
internal object LiveLayoutOverrides {
    var current: LiveLayoutOverride? = null
}
