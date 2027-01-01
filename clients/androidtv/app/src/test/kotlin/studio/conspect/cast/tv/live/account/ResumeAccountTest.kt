package studio.conspect.cast.tv.live.account

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.service.LiveConnection
import studio.conspect.cast.tv.live.service.LiveDestination
import studio.conspect.cast.tv.live.service.LiveIntent
import studio.conspect.cast.tv.live.service.LiveService
import studio.conspect.cast.tv.live.service.MediaRig
import studio.conspect.cast.tv.live.service.LiveCue
import studio.conspect.cast.tv.live.session.EngineHttp
import studio.conspect.cast.tv.live.session.EngineResponse

/** #1081: a running broadcast's sign-in request is answered only by the account that started it. */
class ResumeAccountTest {
    private class Rig(override val accountOwner: String?) : MediaRig {
        override val sending = false
        override fun start(intent: LiveIntent) {}
        override fun stopLive() {}
        override fun stopIso() {}
        override fun micLive(on: Boolean) {}
        override fun cue(cue: LiveCue) {}
        override fun networkChanged() {}
        override fun trimMemory() {}
        override fun release() {}
    }

    private fun connection(owner: String) = ConnectedPublish(
        AccountApi(object : EngineHttp {
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse =
                error("no calls")
        }),
        { ConnectedPublish.AccessResult.Unreachable },
        EngineEntry("eng_1", "org_1", "Studio A", true, null, true, listOf(PublishObject("cam-1", true, true)), emptyList()),
        PublishObject("cam-1", true, true), "0f8fad5b-d9cb-469f-a165-70867728950e", owner = owner)

    @Test fun theOwnerComesFromTheRunningRigNotTheSelection() {
        val previousRig = LiveService.activeRig
        val previousCurrent = LiveConnection.current
        try {
            LiveService.activeRig = Rig("a")
            LiveConnection.current = connection("b") // a later selection by another account
            assertEquals("a", LiveConnection.runningOwner)
            assertFalse(shouldNotifyLiveResume(true, LiveConnection.runningOwner, "b"))
            assertFalse(shouldNotifyLiveResume(true, LiveConnection.runningOwner, null))
            assertTrue(shouldNotifyLiveResume(true, LiveConnection.runningOwner, "a"))
            assertTrue(shouldNotifyLiveResume(false, LiveConnection.runningOwner, "a"))
            assertFalse(shouldNotifyLiveResume(false, LiveConnection.runningOwner, "b"))
            assertFalse(shouldNotifyLiveResume(false, LiveConnection.runningOwner, null))
            LiveService.activeRig = null
            assertNull(LiveConnection.runningOwner)
        } finally {
            LiveService.activeRig = previousRig
            LiveConnection.current = previousCurrent
        }
    }

    @Test fun theRigsDestinationCarriesTheConnectionsAccount() {
        assertEquals("a", LiveDestination.of(connection("a")).accountOwner)
    }
}
