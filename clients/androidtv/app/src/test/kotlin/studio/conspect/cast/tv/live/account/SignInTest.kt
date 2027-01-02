package studio.conspect.cast.tv.live.account

import org.junit.Assert.*
import org.junit.Test
import studio.conspect.cast.tv.live.session.EngineHttp
import studio.conspect.cast.tv.live.session.EngineResponse
import java.net.URI
import java.nio.file.Files

class SignInTest {
    private class Http(val answers: ArrayDeque<EngineResponse?>) : EngineHttp {
        val forms = ArrayList<String>()
        override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
            assertNull("the token call carries no bearer", bearer)
            forms += body.orEmpty()
            return answers.removeFirst() ?: throw java.io.IOException("offline")
        }
    }

    private fun file() = Files.createTempDirectory("si").resolve("pending.json").toFile()
    private fun idToken(claims: String) = "h." + Base64Url.encodeToString(
        org.json.JSONObject(claims).put("aud", OAuthConfig.CLIENT_ID).put("iss", OAuthConfig.AUTH_BASE).toString().toByteArray()) + ".sig"

    @Test fun onlyTheExactIssuerCanSupplyTheBroadcastSubject() {
        fun subject(issuer: String?): String? {
            val claims = org.json.JSONObject().put("sub", "u").put("aud", OAuthConfig.CLIENT_ID).put("iss", issuer)
            val payload = Base64Url.encodeToString(claims.toString().toByteArray())
            return IdToken.subject("""{"id_token":"h.$payload.sig"}""")
        }
        assertEquals("u", subject("https://auth.conspect.studio"))
        for (issuer in listOf(null, "https://auth.conspect.studio/", "https://auth.conspect.studio/api/auth",
            "https://www.auth.conspect.studio", "https://other.example", "http://auth.conspect.studio")) {
            assertNull(subject(issuer))
        }
    }

    @Test fun onlyTheNativeClientCanSupplyTheBroadcastSubject() {
        fun subject(fields: String): String? {
            val payload = Base64Url.encodeToString("""{"iss":"https://auth.conspect.studio","sub":"u",$fields}""".toByteArray())
            return IdToken.subject("""{"id_token":"h.$payload.sig"}""")
        }
        assertEquals("u", subject(""""aud":["studio.conspect.cast.tv"]"""))
        assertNull(subject(""""aud":"another-client""""))
        assertNull(subject(""""aud":["studio.conspect.cast.tv","other"]"""))
        assertNull(subject(""""aud":"studio.conspect.cast.tv","azp":"other""""))
        assertNull(subject(""""azp":"studio.conspect.cast.tv""""))
    }
    private val okTokens = EngineResponse(200, """{"token_type":"Bearer","access_token":"acc","expires_in":900,"refresh_token":"ref","id_token":"${idToken("{\"sub\":\"u\"}")}"}""", null)

    private fun params(url: String) = parseForm(URI(url).rawQuery).mapValues { java.net.URLDecoder.decode(it.value.single(), "UTF-8") }

    /** The registered public client (web migration 0006): exact redirect, S256, least scopes, no secret. */
    @Test fun theAuthorizeRequestMatchesTheRegisteredClient() {
        val s = SignIn(Http(ArrayDeque()), file())
        val url = s.begin()
        assertTrue(url.startsWith("https://auth.conspect.studio/api/auth/oauth2/authorize?"))
        val p = params(url)
        assertEquals("code", p["response_type"]); assertEquals("studio.conspect.cast.tv", p["client_id"])
        assertEquals("studio.conspect.cast.tv:/oauth2/callback", p["redirect_uri"])
        assertEquals("openid offline_access account:fleet:read", p["scope"])
        assertEquals("S256", p["code_challenge_method"]); assertEquals(43, p["code_challenge"]!!.length)
        assertFalse(p.containsKey("client_secret"))
        assertEquals("login", p["prompt"])          // fresh auth_time, never a reused browser session
        assertFalse(p.containsKey("refresh_retry_id"))
    }

    /** The chain deadline comes from the ID token's auth_time, not from when the app received the tokens. */
    @Test fun theChainStartIsTheIdTokensAuthTime() {
        fun b64(s: String) = java.util.Base64.getUrlEncoder().withoutPadding().encodeToString(s.toByteArray())
        val idt = b64("{\"alg\":\"RS256\"}") + "." + b64("{\"iss\":\"https://auth.conspect.studio\",\"aud\":\"studio.conspect.cast.tv\",\"sub\":\"u\",\"auth_time\":1700000000}") + ".sig"
        val resp = EngineResponse(200, """{"token_type":"Bearer","access_token":"acc","expires_in":900,"refresh_token":"ref","id_token":"$idt"}""", null)
        val s = SignIn(Http(ArrayDeque(listOf(resp))), file(), { 1_800_000_000_000L })
        val state = params(s.begin())["state"]!!
        val r = s.complete("studio.conspect.cast.tv:/oauth2/callback?code=abc&state=$state") as SignIn.Result.SignedIn
        assertEquals(1_700_000_000_000L, r.tokens.firstAuthMs)
        assertNull(IdToken.authTimeMs("""{"id_token":"not-a-jwt"}"""))
    }

    @Test fun aRedirectWithTheRightStateSignsInAndRecordsTheChainStart() {
        val http = Http(ArrayDeque(listOf(okTokens)))
        val s = SignIn(http, file(), { 5_000L })
        val state = params(s.begin())["state"]!!
        val r = s.complete("studio.conspect.cast.tv:/oauth2/callback?code=abc&state=$state") as SignIn.Result.SignedIn
        assertEquals(5_000L, r.tokens.firstAuthMs)
        val form = parseForm(http.forms.single()).mapValues { it.value.single() }
        assertEquals("authorization_code", form["grant_type"]); assertEquals("abc", form["code"])
        assertTrue(form.containsKey("code_verifier")); assertFalse(form.containsKey("client_secret"))
    }

    /** The verifier survives a process death while the browser is in front: a new instance completes it. */
    @Test fun thePendingRequestSurvivesTheProcessAndIsTakenOnce() {
        val f = file()
        val state = params(SignIn(Http(ArrayDeque()), f).begin())["state"]!!
        val after = SignIn(Http(ArrayDeque(listOf(okTokens))), f)
        assertTrue(after.complete("studio.conspect.cast.tv:/oauth2/callback?code=abc&state=$state") is SignIn.Result.SignedIn)
        assertEquals(SignIn.Result.Refused("no_pending_request"),
            after.complete("studio.conspect.cast.tv:/oauth2/callback?code=abc&state=$state"))
    }

    @Test fun unrelatedRedirectsDoNotConsumeTheRealBrowserRequest() {
        val http = Http(ArrayDeque(listOf(okTokens)))
        val s = SignIn(http, file())
        val state = params(s.begin())["state"]!!
        val callback = "studio.conspect.cast.tv:/oauth2/callback?"
        for (query in listOf("code=x&state=wrong", "error=access_denied&state=wrong", "code=x&state=$state&state=x")) {
            assertEquals(SignIn.Result.Refused("invalid_redirect"), s.complete(callback + query))
        }
        assertTrue(http.forms.isEmpty())
        assertTrue(s.complete(callback + "code=abc&state=$state") is SignIn.Result.SignedIn)
        assertEquals(1, http.forms.size)
    }

    @Test fun forgedStaleOrRefusedRedirectsAreRefusedWithoutACall() {
        val http = Http(ArrayDeque())
        var now = 0L
        val s = SignIn(http, file(), { now })
        s.begin()
        assertEquals(SignIn.Result.Refused("invalid_redirect"), s.complete("studio.conspect.cast.tv:/oauth2/callback?code=abc&state=forged"))
        val state = params(s.begin())["state"]!!
        now = SignIn.PENDING_TTL_MS + 1
        assertEquals(SignIn.Result.Refused("no_pending_request"), s.complete("studio.conspect.cast.tv:/oauth2/callback?code=abc&state=$state"))
        now = 0
        val st2 = params(s.begin())["state"]!!
        val denied = "studio.conspect.cast.tv:/oauth2/callback?error=access_denied&state=$st2"
        assertEquals(SignIn.Result.Refused("access_denied"), s.complete(denied))
        assertEquals(SignIn.Result.Refused("no_pending_request"), s.complete(denied))
        assertTrue(http.forms.isEmpty())
        assertFalse(s.isCallback("https://evil.example/oauth2/callback?code=x"))
        assertTrue(s.isCallback("studio.conspect.cast.tv:/oauth2/callback?code=x&state=y"))
    }

    @Test fun offlineAndServerErrorsAreRetryableAndInvalidGrantIsNot() {
        for ((answer, expect) in listOf<Pair<EngineResponse?, SignIn.Result>>(
            null to SignIn.Result.Unreachable,
            EngineResponse(0, null, null) to SignIn.Result.Unreachable,
            EngineResponse(503, null, null) to SignIn.Result.Unreachable,
            EngineResponse(400, """{"error":"invalid_grant"}""", null) to SignIn.Result.Refused("invalid_grant"))) {
            val s = SignIn(Http(ArrayDeque(listOf(answer))), file())
            val state = params(s.begin())["state"]!!
            assertEquals(expect, s.complete("studio.conspect.cast.tv:/oauth2/callback?code=abc&state=$state"))
        }
    }

    @Test fun theSubjectIsRecordedAndASignInWithoutOneIsRefused() {
        fun signIn(idTokenField: String): SignIn.Result {
            val body = """{"token_type":"Bearer","access_token":"acc","refresh_token":"ref"$idTokenField}"""
            val s = SignIn(Http(ArrayDeque(listOf(EngineResponse(200, body, null)))), file())
            val state = params(s.begin())["state"]!!
            return s.complete("studio.conspect.cast.tv:/oauth2/callback?code=abc&state=$state")
        }
        val ok = signIn(""","id_token":"${idToken("{\"sub\":\"person-a\"}")}"""") as SignIn.Result.SignedIn
        assertEquals("person-a", ok.tokens.subject)
        for (missing in listOf("", ""","id_token":"${idToken("{}")}"""", ""","id_token":"${idToken("{\"sub\":null}")}"""")) {
            assertEquals(SignIn.Result.Refused("no_subject"), signIn(missing))
        }
    }

    @Test fun installationIdIsAStableUuidV4() {
        val f = Files.createTempDirectory("iid").resolve("id").toFile()
        val a = InstallationId.get(f)
        assertTrue(Regex("[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}").matches(a))
        assertEquals(a, InstallationId.get(f))
    }
}
