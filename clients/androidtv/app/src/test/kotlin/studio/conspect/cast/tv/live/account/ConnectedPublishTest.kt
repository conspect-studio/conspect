package studio.conspect.cast.tv.live.account

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.session.EngineHttp
import studio.conspect.cast.tv.live.session.EngineResponse
import studio.conspect.cast.tv.live.session.PersonReason
import studio.conspect.cast.tv.live.session.RenewOutcome

class ConnectedPublishTest {
    private val grant = """{"grantId":"grt_1","credential":"cgr1.SECRET","redeemBy":"2026-12-24T03:31:00Z",
        "engine":{"baseUrl":"https://studio-a.example.net",
        "openSession":"https://studio-a.example.net/api/v1/account/sessions"},"excludes":null,"attachments":[]}"""
    private val session = """{"sessionId":"ses_1","sessionToken":"ces1.TOKEN","objectId":"cam-1",
        "operations":["publish_camera","publish_mic"],"excludes":null}"""
    private val engine = EngineEntry("eng_1", "org_1", "Studio A", true, null, true,
        listOf(PublishObject("cam-1", true, true)), emptyList())
    private val install = "0f8fad5b-d9cb-469f-a165-70867728950e"

    private fun http(vararg answers: EngineResponse, calls: MutableList<String> = mutableListOf(),
        bodies: MutableList<String> = mutableListOf()) = object : EngineHttp {
        var i = 0
        override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
            calls += "$method $url ${bearer?.take(5)}"
            bodies += body.orEmpty()
            return answers[i++]
        }
    }

    private fun publish(h: EngineHttp, access: ConnectedPublish.AccessResult = ConnectedPublish.AccessResult.Token("acc.X")) =
        ConnectedPublish(AccountApi(h, "https://api.example.net/v0"), { access }, engine, engine.publishObjects[0], install)

    @Test fun opensOnceAndKeepsTheTokenInMemory() {
        val calls = mutableListOf<String>()
        val p = publish(http(EngineResponse(201, grant, null), EngineResponse(201, session, null), calls = calls))
        assertEquals(RenewOutcome.OK to null, p.open())
        assertTrue(!p.openResultUnknown)
        assertEquals("ces1.TOKEN", p.sessionToken())
        assertEquals("https://studio-a.example.net", p.engineBaseUrl)
        assertEquals(listOf("POST https://api.example.net/v0/engines/eng_1/connect acc.X",
            "POST https://studio-a.example.net/api/v1/account/sessions cgr1."), calls)
        assertTrue("toString names no secret", !p.toString().contains("ces1") && !p.toString().contains("cgr1"))
    }

    @Test fun unknownSessionOpenIsNotRetriedOrConfusedWithGrantFailure() {
        val issued = EngineResponse(201, grant, null)
        val rejected = EngineResponse(403, null, null)
        for ((answers, unknown) in listOf(
            listOf(rejected) to false,
            listOf(issued, rejected) to false,
            listOf(issued, EngineResponse(0, null, null)) to true, // EngineHttp maps I/O failure to zero
            listOf(issued, EngineResponse(408, null, null)) to true,
            listOf(issued, EngineResponse(503, null, null)) to true,
            listOf(issued, EngineResponse(201, "{}", null)) to true,
            listOf(issued) to true, // transport throws after the second call is recorded
        )) {
            val calls = mutableListOf<String>()
            val p = publish(http(*answers.toTypedArray(), calls = calls))
            assertEquals(RenewOutcome.BACKEND_UNREACHABLE to null, p.open())
            assertEquals(unknown, p.openResultUnknown)
            assertEquals(if (answers.first().status == 201) 2 else 1, calls.size)
            assertEquals(if (answers.first().status == 201) 1 else 0, calls.count { it.endsWith(" cgr1.") })
        }
    }

    @Test fun newConnectAfterLostReplyRedeemsOnlyTheFreshGrant() {
        val requests = mutableListOf<Triple<String, String, String?>>()
        val transport = object : EngineHttp {
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
                requests += Triple(method, url, bearer)
                return when (requests.size) {
                    1 -> EngineResponse(201, grant, null)
                    2 -> EngineResponse(0, null, null)
                    3 -> EngineResponse(201, grant.replace("grt_1", "grt_2").replace("cgr1.SECRET", "cgr1.FRESH"), null)
                    4 -> EngineResponse(201, session, null)
                    else -> error("unexpected request")
                }
            }
        }
        val first = publish(transport)
        assertEquals(RenewOutcome.BACKEND_UNREACHABLE to null, first.open())
        assertTrue(first.openResultUnknown)
        val connect = "https://api.example.net/v0/engines/eng_1/connect"
        val open = "https://studio-a.example.net/api/v1/account/sessions"
        val firstAttempt = listOf(Triple("POST", connect, "acc.X"), Triple("POST", open, "cgr1.SECRET"))
        assertEquals(firstAttempt, requests)

        val second = publish(transport)
        assertEquals(RenewOutcome.OK to null, second.open())
        assertEquals(firstAttempt + listOf(Triple("POST", connect, "acc.X"), Triple("POST", open, "cgr1.FRESH")), requests)
    }

    @Test fun abandonedConnectClosesOnlyItsOwnSessionOnceEvenOnTransportFailure() {
        val calls = mutableListOf<String>()
        // No third response: the DELETE fails after the fake records it.
        val p = publish(http(EngineResponse(201, grant, null), EngineResponse(201, session, null), calls = calls))
        p.discardUnclaimed()
        assertEquals(RenewOutcome.OK to null, p.open())
        p.discardUnclaimed()
        p.discardUnclaimed()
        assertEquals(3, calls.size)
        assertEquals("DELETE https://studio-a.example.net/api/v1/account/sessions/ses_1 ces1.", calls.last())
        assertNull(p.engineBaseUrl)
        assertTrue(runCatching { p.sessionToken() }.isFailure)
    }

    @Test fun returnUsesItsOwnOutputSessionWithoutReplacingPublish() {
        val play = """{"sessionId":"ses_2","sessionToken":"ces1.PLAY","objectId":"out-1",
            "operations":["play_return"],"excludes":["cam-1"]}"""
        val target = engine.copy(returnOutputs = listOf(ReturnOutput("out-1", listOf("cam-1"))))
        val bodies = mutableListOf<String>()
        val h = http(EngineResponse(201, grant, null), EngineResponse(201, session, null),
            EngineResponse(201, grant.replace("cgr1.SECRET", "cgr1.SECOND"), null), EngineResponse(201, play, null), bodies = bodies)
        val p = ConnectedPublish(AccountApi(h, "https://api.example.net/v0"),
            { ConnectedPublish.AccessResult.Token("acc.X") }, target, target.publishObjects.first(), install)
        assertEquals(RenewOutcome.OK to null, p.open())
        assertEquals("ces1.PLAY", p.openReturn("out-1").second.token)
        val request = org.json.JSONObject(bodies[2])
        assertEquals("out-1", request.getString("objectId"))
        assertEquals("cam-1", request.getString("publishingObjectId"))
        assertEquals(1, request.getJSONArray("operations").length())
        assertEquals("play_return", request.getJSONArray("operations").getString(0))
        assertEquals("ces1.TOKEN", p.sessionToken())
    }

    @Test fun returnRejectsWrongObjectScopeOrMissingExclusion() {
        val target = engine.copy(returnOutputs = listOf(ReturnOutput("out-1", listOf("cam-1"))))
        val play = """{"sessionId":"ses_2","sessionToken":"ces1.PLAY","objectId":"out-1",
            "operations":["play_return"],"excludes":["cam-1"]}"""
        for (bad in listOf(play.replace("out-1", "out-2"), play.replace("play_return", "publish_camera"),
            play.replace("cam-1", "cam-2"), play.replace("[\"cam-1\"]", "null"))) {
            val calls = mutableListOf<String>()
            val h = http(EngineResponse(201, grant, null), EngineResponse(201, bad, null),
                EngineResponse(204, null, null), calls = calls)
            val p = ConnectedPublish(AccountApi(h, "https://api.example.net/v0"),
                { ConnectedPublish.AccessResult.Token("acc.X") }, target, target.publishObjects.first(), install)
            assertTrue(runCatching { p.openReturn("out-1") }.exceptionOrNull() is IllegalArgumentException)
            assertEquals("DELETE https://studio-a.example.net/api/v1/account/sessions/ses_2 ces1.", calls.last())
        }
    }

    @Test fun refusalsMapToTheSupervisorsOutcomes() {
        assertEquals(RenewOutcome.REFRESH_REFUSED to null, publish(http(), ConnectedPublish.AccessResult.RefreshRefused).renew())
        assertEquals(RenewOutcome.BACKEND_UNREACHABLE to null, publish(http(), ConnectedPublish.AccessResult.Unreachable).renew())
        assertEquals(RenewOutcome.BACKEND_UNREACHABLE to null, publish(http(EngineResponse(503, null, null))).renew())
        assertEquals(RenewOutcome.OK to PersonReason.MEMBER_REMOVED,
            publish(http(EngineResponse(410, null, "https://conspect.studio/problems/member-removed"))).renew())
    }

    @Test fun connectUnauthorizedInvalidatesMatchingTokenAndRemainsRetryable() {
        val rejected = mutableListOf<String>()
        val p = ConnectedPublish(AccountApi(http(EngineResponse(401, null, null)), "https://api.example.net/v0"),
            { ConnectedPublish.AccessResult.Token("acc.rejected") }, engine, engine.publishObjects[0], install,
            onAccessRejected = rejected::add)
        assertEquals(RenewOutcome.BACKEND_UNREACHABLE to null, p.renew())
        assertEquals(listOf("acc.rejected"), rejected)
    }

    @Test fun personRefusalAndTransientResponseDoNotInvalidateAccessToken() {
        val rejected = mutableListOf<String>()
        val api = AccountApi(http(EngineResponse(410, null, "https://conspect.studio/problems/member-removed"),
            EngineResponse(503, null, null)), "https://api.example.net/v0")
        val p = ConnectedPublish(api, { ConnectedPublish.AccessResult.Token("acc.keep") }, engine,
            engine.publishObjects[0], install, onAccessRejected = rejected::add)
        assertEquals(RenewOutcome.OK to PersonReason.MEMBER_REMOVED, p.renew())
        assertEquals(RenewOutcome.BACKEND_UNREACHABLE to null, p.renew())
        assertTrue(rejected.isEmpty())
    }

    @Test fun memberRemovalNeverOpensLiveEvenWithAnEarlierSession() {
        val refusal = EngineResponse(410, null, "https://conspect.studio/problems/member-removed")
        val p = publish(http(refusal, EngineResponse(201, grant, null), EngineResponse(201, session, null), refusal))
        fun enter(): Boolean {
            val (outcome, person) = p.open()
            return p.canEnterLive(outcome, person)
        }
        assertTrue(!enter())
        assertNull(p.engineBaseUrl)
        assertTrue(enter())
        assertTrue(!enter())
    }

    @Test fun aFailedRenewalKeepsTheOldSession() {
        val p = publish(http(EngineResponse(201, grant, null), EngineResponse(201, session, null), EngineResponse(503, null, null)))
        p.open()
        assertEquals(RenewOutcome.BACKEND_UNREACHABLE, p.renew().first)
        assertEquals("ces1.TOKEN", p.sessionToken())
    }

    @Test fun noTokenBeforeOpen() {
        val p = publish(http())
        assertNull(runCatching { p.sessionToken() }.getOrNull())
    }
}
