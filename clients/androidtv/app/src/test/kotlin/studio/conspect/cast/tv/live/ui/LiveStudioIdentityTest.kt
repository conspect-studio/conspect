package studio.conspect.cast.tv.live.ui

import org.junit.Assert.assertEquals
import org.junit.Test
import studio.conspect.cast.tv.live.service.LiveIntent

class LiveStudioIdentityTest {
    private val active = LiveIntent(
        "active-engine", "active-source", camera = true, mic = true, iso = false,
        returnOn = false, startedAtMs = 1, destination = "On-Air Studio",
    )

    @Test fun aDifferentEngineOrSourceKeepsTheActiveBroadcastName() {
        assertEquals("On-Air Studio", liveStudioLabel(otherLiveBroadcast(active, "other-engine", active.objectId), "Incoming"))
        assertEquals("On-Air Studio", liveStudioLabel(otherLiveBroadcast(active, active.engineId, "other-source"), "Incoming"))
    }

    @Test fun aMatchingOrAbsentBroadcastUsesTheIncomingName() {
        assertEquals("Incoming", liveStudioLabel(otherLiveBroadcast(active, active.engineId, active.objectId), "Incoming"))
        assertEquals("Incoming", liveStudioLabel(otherLiveBroadcast(null, active.engineId, active.objectId), "Incoming"))
    }

    @Test fun anUnnamedOtherBroadcastDoesNotBorrowTheIncomingName() {
        assertEquals("Studio", liveStudioLabel(active.copy(destination = null), "Incoming"))
        assertEquals("Studio", liveStudioLabel(null, null))
    }
}
