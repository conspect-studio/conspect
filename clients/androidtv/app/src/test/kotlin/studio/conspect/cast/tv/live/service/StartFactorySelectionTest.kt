package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertFalse
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.account.AccountApi
import studio.conspect.cast.tv.live.account.ConnectedPublish
import studio.conspect.cast.tv.live.account.EngineEntry
import studio.conspect.cast.tv.live.account.PublishObject
import studio.conspect.cast.tv.live.session.EngineHttp
import studio.conspect.cast.tv.live.session.EngineResponse
import studio.conspect.cast.tv.live.session.RenewOutcome

class StartFactorySelectionTest {
    @Test fun connectHandoffReleasesTheSourceEvenWhenTheScreenHasGone() {
        val previous = LiveConnection.current
        val previousIntent = LiveService.activeIntent
        try {
            LiveService.activeIntent = null
            val a = connected("engine-a", "cam-1")
            val replacement = connected("engine-a", "cam-1")
            LiveConnection.current = a
            for ((engine, source) in listOf("engine-b" to "cam-1", "engine-a" to "cam-2")) {
                assertTrue(LiveConnection.beginConnect(engine, source))
                LiveConnection.endConnect(engine, source, null, unknown = true, screenCurrent = false)
                assertFalse(LiveConnection.isConnecting(engine, source))
                assertSame(a, LiveConnection.current)
            }
            for (visible in listOf(false, true)) {
                LiveConnection.current = a
                assertTrue(LiveConnection.beginConnect("engine-a", "cam-1"))
                LiveConnection.endConnect("engine-a", "cam-1", null, unknown = false, screenCurrent = visible)
                assertSame(a, LiveConnection.current)
                assertTrue(LiveConnection.beginConnect("engine-a", "cam-1"))
                LiveConnection.endConnect("engine-a", "cam-1", null, unknown = true, screenCurrent = visible)
                assertTrue(LiveConnection.current == null)
                assertFalse(LiveConnection.isConnecting("engine-a", "cam-1"))
            }
            LiveConnection.current = a
            assertTrue(LiveConnection.beginConnect("engine-a", "cam-1"))
            LiveConnection.endConnect("engine-a", "cam-1", replacement, unknown = false, screenCurrent = false)
            assertTrue(LiveConnection.current == null)
            assertTrue(LiveConnection.beginConnect("engine-a", "cam-1"))
            LiveConnection.endConnect("engine-a", "cam-1", replacement, unknown = false, screenCurrent = true)
            assertSame(replacement, LiveConnection.current)
            assertFalse(LiveConnection.isConnecting("engine-a", "cam-1"))
        } finally {
            LiveConnection.endConnect("engine-a", "cam-1", null, unknown = false, screenCurrent = false)
            LiveConnection.endConnect("engine-b", "cam-1", null, unknown = false, screenCurrent = false)
            LiveConnection.endConnect("engine-a", "cam-2", null, unknown = false, screenCurrent = false)
            LiveService.activeIntent = previousIntent
            LiveConnection.current = previous
        }
    }

    @Test fun pendingConnectPreventsStartAndDuplicateConnectUntilHandoff() {
        val previousFactory = LiveService.rigFactory
        val previousIntent = LiveService.activeIntent
        val previousBroadcast = LiveService.activeBroadcast
        try {
            LiveService.activeBroadcast = false
            LiveService.rigFactory = { _, _, _ -> error("not invoked") }
            assertTrue(LiveConnection.beginConnect("engine-a", "cam-1"))
            assertFalse(LiveConnection.beginConnect("engine-a", "cam-1"))
            assertFalse(LiveConnection.installForStart("engine-a", "cam-1"))
            assertTrue(LiveConnection.installForStart("engine-b", "cam-1"))
            LiveConnection.endConnect("engine-a", "cam-1", null, unknown = false, screenCurrent = true)
            assertTrue(LiveConnection.installForStart("engine-a", "cam-1"))
            LiveService.activeIntent = LiveIntent("engine-a", "cam-1", true, false, true, false, 42L, sending = false)
            assertFalse(LiveConnection.beginConnect("engine-a", "cam-1"))
        } finally {
            LiveConnection.endConnect("engine-a", "cam-1", null, unknown = false, screenCurrent = false)
            LiveService.rigFactory = previousFactory
            LiveService.activeBroadcast = previousBroadcast
            LiveService.activeIntent = previousIntent
        }
    }

    @Test fun reconnectChecksTheRunningSourceNotTheNextSelection() {
        val previous = LiveService.activeIntent
        try {
            LiveService.activeIntent = LiveIntent("engine-a", "cam-1", true, false, false, false, 42L)
            assertTrue(LiveConnection.isRunningSource("engine-a", "cam-1"))
            assertFalse(LiveConnection.isRunningSource("engine-b", "cam-1"))
            assertFalse(LiveConnection.isRunningSource("engine-a", "cam-2"))
            LiveService.activeIntent = null
            assertFalse(LiveConnection.isRunningSource("engine-a", "cam-1"))
        } finally {
            LiveService.activeIntent = previous
        }
    }

    @Test fun refusesStartWithoutDestinationButPreservesExplicitOverrides() {
        val previousFactory = LiveService.rigFactory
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

            // End the explicit override before exercising real destination replacement.
            LiveService.rigFactory = null
            val a = connected("engine-a", "object-a")
            LiveConnection.current = a
            assertTrue(LiveConnection.installForStart("engine-a", "object-a"))
            val factoryA = LiveService.rigFactory
            assertTrue(factoryA != null)
            val factoryBeforeB = LiveService.rigFactory

            LiveService.activeBroadcast = true
            val activeA = LiveService.rigFactory
            val bWhileActive = connected("engine-b", "object-b")
            LiveConnection.current = bWhileActive
            assertTrue(LiveConnection.installForStart("engine-b", "object-b"))
            assertSame(activeA, LiveService.rigFactory)
            LiveService.activeBroadcast = false

            val b = connected("engine-b", "object-b")
            LiveConnection.current = b
            LiveDestination.of(bWhileActive).onPublishHeld!!.invoke() // same source, different session owner
            assertSame(b, LiveConnection.current)
            assertTrue(LiveConnection.installForStart("engine-b", "object-b"))
            val factoryB = LiveService.rigFactory
            assertTrue(factoryB !== factoryA)
            assertTrue(factoryB !== factoryBeforeB)

            LiveService.activeBroadcast = true
            val activeDestination = LiveDestination.of(b)
            activeDestination.onPublishHeld!!.invoke()
            assertSame(null, LiveConnection.current)
            assertSame(b.publish, activeDestination.sourceGrants)
            assertSame(factoryB, LiveService.rigFactory)
            LiveService.activeBroadcast = false
            assertFalse(LiveConnection.installForStart("engine-b", "object-b"))

            LiveConnection.current = null // sign-out must not leave the prior connected factory usable
            assertFalse(LiveConnection.installForStart("engine-a", "object-a"))
            assertSame(factoryB, LiveService.rigFactory) // retained until a fresh connection replaces it
        } finally {
            LiveService.rigFactory = previousFactory
            LiveConnection.current = previousCurrent
            LiveService.activeBroadcast = previousBroadcast
            LiveService.activeRig = previousActiveRig
        }
    }

    private fun connected(engineId: String, objectId: String): ConnectedPublish {
        val engine = EngineEntry(engineId, "org", engineId, true, null, true,
            listOf(PublishObject(objectId, true, false)), emptyList())
        val grant = """{"grantId":"grt_1","credential":"cgr1.SECRET","redeemBy":"2026-12-24T03:31:00Z",
            "engine":{"baseUrl":"https://$engineId.example.net","openSession":"https://$engineId.example.net/api/v1/account/sessions"},"excludes":null,"attachments":[]}"""
        val session = """{"sessionId":"ses_1","sessionToken":"ces1.TOKEN","objectId":"$objectId",
            "operations":["publish_camera"],"excludes":null}"""
        val liveHttp = object : EngineHttp {
            private var next = 0
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse =
                if (next++ == 0) EngineResponse(201, grant, null) else EngineResponse(201, session, null)
        }
        val connected = ConnectedPublish(AccountApi(liveHttp), { ConnectedPublish.AccessResult.Token("acc.token") },
            engine, engine.publishObjects.single(), "0f8fad5b-d9cb-469f-a165-70867728950e")
        assertTrue(connected.open().first == RenewOutcome.OK)
        return connected
    }
}
