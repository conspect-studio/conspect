package studio.conspect.cast.tv.live.account

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.live.session.EngineHttp
import studio.conspect.cast.tv.live.session.EngineResponse

class EnginesTest {
    private val enginesJson = """{"engines":[{"engineId":"mch_1","orgId":"org_1","name":"Studio A","online":true,
        "lastSeenAtMs":null,"canConnect":true,"publishObjects":[{"id":"phone-cam-1","kinds":["camera","mic"]}],
        "returnOutputs":[{"id":"programme","excludes":[]},{"id":"return-phone-1","excludes":["phone-cam-1"]}]}]}"""

    @Test fun picksTheMixMinusReturnNeverTheProgramme() {
        val e = EngineJson.engines(enginesJson).single()
        assertEquals(PublishObject("phone-cam-1", camera = true, mic = true), e.publishObjects.single())
        assertEquals("return-phone-1", e.returnFor("phone-cam-1")?.id)
        assertNull(e.returnFor("other-cam"))
        assertNull(e.lastSeenAtMs)
    }

    @Test fun connectBodyFollowsContract() {
        val id = "3f0c5b1e-6d9a-4a51-9a3c-2b7f0e1d4c55"
        val o = JSONObject(EngineJson.connectBody("org_1", id, "phone-cam-1",
            setOf(Operation.PUBLISH_MIC, Operation.PUBLISH_CAMERA), 4))
        assertEquals("[\"publish_camera\",\"publish_mic\"]", o.getJSONArray("operations").toString())
        assertFalse(o.has("programmeAudio"))
        val r = JSONObject(EngineJson.connectBody("org_1", id, "return-phone-1", setOf(Operation.PLAY_RETURN), 4, "phone-cam-1"))
        assertEquals("phone-cam-1", r.getString("publishingObjectId"))
        assertThrows(IllegalArgumentException::class.java) {
            EngineJson.connectBody("o", id, "x", setOf(Operation.PLAY_RETURN, Operation.PUBLISH_MIC), 4)
        }
        assertThrows(IllegalArgumentException::class.java) { EngineJson.connectBody("o", "not-a-uuid", "x", setOf(Operation.PUBLISH_MIC), 4) }
        assertThrows(IllegalArgumentException::class.java) { EngineJson.connectBody("o", id, "x", setOf(Operation.PUBLISH_MIC), 13) }
    }

    private val grantJson = """{"grantId":"grt_1","credential":"cgr1.SECRET","redeemBy":"2026-12-24T03:31:00Z",
        "sessionEndsAt":"2026-12-24T07:30:00Z","engine":{"engineId":"mch_1","baseUrl":"https://studio-a.example.net",
        "openSession":"https://studio-a.example.net/api/v1/account/sessions"},"excludes":null,
        "attachments":[{"transport":"moq","exchange":{"method":"POST","url":"https://studio-a.example.net/api/v1/sources/phone-cam-1/moq-publish"},
        "protocol":"moqt-16","frontDoor":"udp/443","broadcast":"phone-cam-1"},
        {"transport":"carrier-pigeon"},
        {"transport":"webrtc","signal":{"kind":"whip","url":"https://studio-a.example.net/api/v1/whip/phone-cam-1"},"iceServers":[]}]}"""

    @Test fun grantKeepsOrderSkipsUnknownAndHidesCredential() {
        val g = EngineJson.grant(grantJson)
        assertTrue(g.attachments[0] is Attachment.Moq)
        assertTrue(g.attachments[1] is Attachment.WebRtc)
        assertEquals(2, g.attachments.size)
        assertFalse(g.toString().contains("SECRET"))
        assertEquals(java.time.Instant.parse("2026-12-24T07:30:00Z").toEpochMilli(), g.sessionEndsAtMs)
    }

    @Test fun grantRefusesEngineUrlsOffTheEngineOrCleartext() {
        assertThrows(IllegalArgumentException::class.java) { EngineJson.grant(grantJson.replace("\"baseUrl\":\"https://", "\"baseUrl\":\"http://")) }
        assertThrows(IllegalArgumentException::class.java) {
            EngineJson.grant(grantJson.replace("\"openSession\":\"https://studio-a.example.net", "\"openSession\":\"https://evil.example"))
        }
        // An attachment pointing elsewhere is dropped, never dialled with the session token.
        val g = EngineJson.grant(grantJson.replace("\"url\":\"https://studio-a.example.net/api/v1/whip", "\"url\":\"https://evil.example/api/v1/whip"))
        assertEquals(1, g.attachments.size)
    }

    @Test fun sessionOpenUsesGrantOnceInHeaderAndKeepsTokenOutOfToString() {
        val calls = ArrayList<Triple<String, String, String?>>()
        val http = object : EngineHttp {
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
                calls += Triple(method, url, bearer)
                return EngineResponse(201, """{"sessionId":"ses_1","sessionToken":"ces1.TOKEN","objectId":"phone-cam-1",
                    "operations":["publish_camera"],"endsAt":"2026-12-24T07:30:00Z","excludes":null}""", null)
            }
        }
        val api = AccountApi(http)
        val s = api.openSession(EngineJson.grant(grantJson))
        assertEquals(Triple("POST", "https://studio-a.example.net/api/v1/account/sessions", "cgr1.SECRET"), calls.single())
        assertFalse(s.toString().contains("TOKEN"))
        assertEquals("ces1.TOKEN", s.token)
    }

    @Test fun grantRevokeRequiresAnAcknowledgedDelete() {
        var status = 204
        var calls = 0
        val http = object : EngineHttp {
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
                calls++
                assertEquals("DELETE", method)
                assertEquals("https://api.example.net/v0/engines/engine%2Fid/grants/grant%20id", url)
                assertEquals("account-access", bearer)
                assertNull(body)
                return EngineResponse(status, null, "/problems/not-found".takeIf { status == 404 })
            }
        }
        val api = AccountApi(http, "https://api.example.net/v0")
        fun revoke() = api.revokeGrant("account-access", "engine/id", "grant id")
        revoke()
        revoke() // The server also returns 204 for an already-revoked grant.
        for (refused in listOf(200, 401, 403, 404, 503)) {
            status = refused
            val e = assertThrows(AccountRefused::class.java) { revoke() }
            assertEquals(refused, e.status)
        }
        assertEquals(7, calls)
    }

    @Test fun refusalsAreTyped() {
        val http = object : EngineHttp {
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String) =
                EngineResponse(409, "{}", "/problems/engine-offline")
        }
        val e = assertThrows(AccountRefused::class.java) { AccountApi(http).engines("a") }
        assertEquals(409, e.status)
        assertEquals("https://api.conspect.studio/v0/users/me/engines", "${OAuthConfig.API_BASE}/users/me/engines")
    }

    @Test fun rfc3339ParsesUtcFractionsAndOffsets() {
        assertEquals(1_798_097_400_000L, rfc3339Ms("2026-12-24T07:30:00Z"))
        assertEquals(1_798_097_400_250L, rfc3339Ms("2026-12-24T07:30:00.25Z"))
        assertEquals(1_798_097_400_000L, rfc3339Ms("2026-12-24T08:30:00+01:00"))
        assertNull(rfc3339Ms("2026-13-24T07:30:00Z"))
        assertNull(rfc3339Ms("yesterday"))
    }

    @Test fun base64UrlMatchesRfc4648() {
        val cases = mapOf("" to "", "f" to "Zg", "fo" to "Zm8", "foo" to "Zm9v", "foob" to "Zm9vYg", "fooba" to "Zm9vYmE", "foobar" to "Zm9vYmFy")
        for ((k, v) in cases) assertEquals(v, Base64Url.encodeToString(k.toByteArray()))
        assertEquals("-__-", Base64Url.encodeToString(byteArrayOf(0xfb.toByte(), 0xff.toByte(), 0xfe.toByte())))
        // decode (ID token payloads; java.util.Base64 is API 26): the inverse, with or without padding.
        for (k in cases.keys) assertEquals(k, String(Base64Url.decode(Base64Url.encodeToString(k.toByteArray()))))
        assertEquals("fo", String(Base64Url.decode("Zm8=")))
        assertEquals(listOf(0xfb, 0xff, 0xfe), Base64Url.decode("-__-").map { it.toInt() and 0xff })
    }
}
