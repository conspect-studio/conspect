package studio.conspect.cast.tv.live.account

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.service.LiveConnection
import studio.conspect.cast.tv.live.service.LiveService
import studio.conspect.cast.tv.live.session.EngineHttp
import studio.conspect.cast.tv.live.session.EngineResponse
import studio.conspect.cast.tv.live.session.RenewOutcome
import java.nio.file.Files

/** #1081: a connection stays with the account that made it, through an account switch on the same phone. */
class AccountFenceTest {
    private val plain = object : Sealer {
        override fun seal(plain: ByteArray, aad: ByteArray) = plain
        override fun open(sealed: ByteArray, aad: ByteArray) = sealed
    }

    private fun store() = TokenStore(Files.createTempDirectory("fence").resolve("account.bin").toFile(), plain)

    private val noCalls = object : EngineHttp {
        override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse =
            error("no token request expected: $url")
    }

    private fun person(sub: String, access: String = "acc-$sub") = Tokens(access, 900_000, "ref-$sub", sub)

    private val grant = """{"grantId":"grt_1","credential":"cgr1.SECRET","redeemBy":"2026-12-24T03:31:00Z",
        "engine":{"baseUrl":"https://studio-a.example.net",
        "openSession":"https://studio-a.example.net/api/v1/account/sessions"},"excludes":null,"attachments":[]}"""
    private val session = """{"sessionId":"ses_1","sessionToken":"ces1.TOKEN","objectId":"cam-1",
        "operations":["publish_camera"],"excludes":null}"""
    private val engine = EngineEntry("eng_1", "org_1", "Studio A", true, null, true,
        listOf(PublishObject("cam-1", true, false)), listOf(ReturnOutput("out-1", listOf("cam-1"))))

    /** Engine and backend: records the bearer of every connect. */
    private class Backend(private val grant: String, private val session: String) : EngineHttp {
        val connects = ArrayList<String?>()
        var calls = 0
        override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
            calls++
            return if (url.endsWith("/connect")) { connects += bearer; EngineResponse(201, grant, null) }
            else EngineResponse(201, session, null)
        }
    }

    private fun connection(tokens: AccessTokens, owner: String, backend: Backend) = ConnectedPublish(
        AccountApi(backend, "https://api.example.net/v0"), { tokens.getFor(owner) }, engine, engine.publishObjects[0],
        "0f8fad5b-d9cb-469f-a165-70867728950e", onAccessRejected = tokens::rejectAccessToken, owner = owner)

    @Test fun anotherAccountCannotRenewOrOpenAReturnAndTheOwnerRecovers() {
        val tokens = AccessTokens(noCalls, store(), { 0L }, "https://a/t", "https://a/r")
        // Revoking the replaced refresh token is best effort; noCalls failing it does not fail the sign-in.
        assertTrue(tokens.signedIn(person("a")))
        val backend = Backend(grant, session)
        val connected = connection(tokens, "a", backend)
        assertEquals(RenewOutcome.OK to null, connected.open())

        assertTrue(tokens.signedIn(person("b")))
        val before = backend.calls
        assertEquals(RenewOutcome.REFRESH_REFUSED to null, connected.renew())
        assertTrue(runCatching { connected.openReturn("out-1") }.isFailure)
        assertEquals(before, backend.calls)
        assertEquals("the running engine session is kept", "ces1.TOKEN", connected.sessionToken())

        assertTrue(tokens.signedIn(person("a", "acc-a2")))
        assertEquals(RenewOutcome.OK to null, connected.renew())
        assertEquals(listOf<String?>("acc-a", "acc-a2"), backend.connects)
    }

    @Test fun anotherAccountsExpiredTokenIsNeitherRefreshedNorWritten() {
        val st = store()
        st.save(Tokens("", 0, "ref-b", "b"))
        val tokens = AccessTokens(noCalls, st, { 0L }, "https://a/t")
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, tokens.getFor("a"))
        assertNull(st.loadRefreshState()?.refreshRetryId)
    }

    @Test fun theSubjectSurvivesRefreshAndRestart() {
        val st = store()
        st.save(Tokens("", 0, "ref-1", "a"))
        val refreshed = object : EngineHttp {
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String) =
                EngineResponse(200, """{"token_type":"Bearer","access_token":"acc-2","expires_in":900,"refresh_token":"ref-2"}""", null)
        }
        val first = AccessTokens(refreshed, st, { 0L }, "https://a/t")
        assertEquals(ConnectedPublish.AccessResult.Token("acc-2"), first.getFor("a"))
        assertEquals(ConnectedPublish.AccessResult.Token("acc-2") to "a", first.owned())
        assertEquals("a", st.loadRefreshState()?.subject)
        val restarted = AccessTokens(refreshed, st, { 0L }, "https://a/t")
        assertEquals(ConnectedPublish.AccessResult.Token("acc-2"), restarted.getFor("a"))
        assertEquals("a", restarted.currentSubject)
    }

    @Test fun signOutAndARefusedRefreshLeaveNoCurrentSubject() {
        val refused = object : EngineHttp {
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String) =
                EngineResponse(400, """{"error":"invalid_grant"}""", null)
        }
        val tokens = AccessTokens(refused, store(), { 0L }, "https://a/t")
        assertTrue(tokens.signedIn(person("a")))
        assertTrue(tokens.signOut())
        assertNull(tokens.currentSubject)
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, tokens.getFor("a"))
        assertTrue(tokens.signedIn(Tokens("old", 0, "ref-a", "a")))
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, tokens.getFor("a"))
        assertNull(tokens.currentSubject)
    }

    @Test fun anotherAccountsSelectionDoesNotStartABroadcast() {
        val previousCurrent = LiveConnection.current
        val previousAccount = LiveConnection.account
        val previousFactory = LiveService.rigFactory
        try {
            val tokens = AccessTokens(noCalls, store(), { 0L }, "https://a/t", "https://a/r")
            assertTrue(tokens.signedIn(person("a")))
            val connected = connection(tokens, "a", Backend(grant, session))
            assertEquals(RenewOutcome.OK to null, connected.open())
            LiveConnection.account = tokens
            LiveConnection.current = connected
            assertTrue(LiveConnection.installFor("eng_1", "cam-1"))
            assertTrue(tokens.signedIn(person("b")))
            assertFalse(LiveConnection.installFor("eng_1", "cam-1"))
            assertTrue(tokens.signedIn(person("a")))
            assertTrue(LiveConnection.installFor("eng_1", "cam-1"))
        } finally {
            LiveConnection.current = previousCurrent
            LiveConnection.account = previousAccount
            LiveService.rigFactory = previousFactory
        }
    }
}
