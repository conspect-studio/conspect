package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class StartFactorySelectionTest {
    @Test fun refusesStartWithoutDestinationButPreservesExplicitOverrides() {
        val previous = LiveService.rigFactory
        val previousCurrent = LiveConnection.current
        val previousBroadcast = LiveService.activeBroadcast
        val previousActiveRig = LiveService.activeRig
        try {
            LiveService.activeBroadcast = false
            LiveService.activeRig = null
            LiveConnection.current = null
            LiveService.rigFactory = null
            assertFalse(LiveConnection.installForStart("engine", "object"))

            val override: (android.content.Context, LiveIntent, () -> Unit) -> MediaRig = { _, _, _ -> error("not invoked") }
            LiveService.rigFactory = override
            assertTrue(LiveConnection.installForStart("stale-engine", "stale-object"))
            assertTrue(LiveService.rigFactory === override)
        } finally {
            LiveService.rigFactory = previous
            LiveConnection.current = previousCurrent
            LiveService.activeBroadcast = previousBroadcast
            LiveService.activeRig = previousActiveRig
        }
    }
}
