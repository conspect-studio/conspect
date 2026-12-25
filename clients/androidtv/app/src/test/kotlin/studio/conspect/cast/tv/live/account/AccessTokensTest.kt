package studio.conspect.cast.tv.live.account

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import studio.conspect.cast.tv.live.session.EngineHttp
import studio.conspect.cast.tv.live.session.EngineResponse
import java.nio.file.Files

class AccessTokensTest {
    private val plain = object : Sealer {
        override fun seal(plain: ByteArray, aad: ByteArray) = plain
        override fun open(sealed: ByteArray, aad: ByteArray) = sealed
    }

    private fun store() = TokenStore(Files.createTempDirectory("acc").resolve("account.bin").toFile(), plain)

    private class Http(val answers: ArrayDeque<EngineResponse?>) : EngineHttp {
        val forms = ArrayList<String>()
        override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
            forms += body.orEmpty()
            return answers.removeFirst() ?: throw java.io.IOException("offline")
        }
    }

    private fun ok(access: String, refresh: String? = null, expiresS: Int = 900) = EngineResponse(200,
        """{"token_type":"Bearer","access_token":"$access","expires_in":$expiresS${refresh?.let { ",\"refresh_token\":\"$it\"" } ?: ""}}""", null)

    @Test fun anExpiredAccessTokenIsRefreshedInTheBackground() {
        val s = store(); var now = 0L
        val http = Http(ArrayDeque(listOf(ok("acc.2", "ref.2"))))
        val a = AccessTokens(http, s, { now }, "https://auth.example.net/token")
        a.signedIn(Tokens("acc.1", 900_000, "ref.1", null))
        assertEquals(ConnectedPublish.AccessResult.Token("acc.1"), a.get())
        assertTrue(http.forms.isEmpty())
        now = 2 * 60 * 60_000L                                   // two hours offline: expired
        assertEquals(ConnectedPublish.AccessResult.Token("acc.2"), a.get())
        assertTrue(http.forms.single().contains("grant_type=refresh_token") && http.forms.single().contains("refresh_token=ref.1"))
        assertEquals("ref.2", s.loadRefresh())                   // rotated token kept
    }

    @Test fun afterAProcessRestartTheStoredRefreshTokenIsUsed() {
        val s = store(); s.save(Tokens("x", 0, "ref.9", null))
        val a = AccessTokens(Http(ArrayDeque(listOf(ok("acc.3")))), s, { 0L }, "https://auth.example.net/token")
        assertEquals(ConnectedPublish.AccessResult.Token("acc.3"), a.get())
        assertEquals("ref.9", s.loadRefresh())                   // no rotation: the old one stays
    }

    @Test fun offlineIsUnreachableAndInvalidGrantIsOnlyRefused() {
        val s = store(); s.save(Tokens("x", 0, "ref.1", null))
        val a = AccessTokens(Http(ArrayDeque(listOf(null, EngineResponse(503, null, null),
            EngineResponse(400, """{"error":"invalid_grant"}""", null)))), s, { 0L }, "https://auth.example.net/token")
        assertEquals(ConnectedPublish.AccessResult.Unreachable, a.get())
        assertEquals(ConnectedPublish.AccessResult.Unreachable, a.get())
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, a.get())
    }

    @Test fun signedOutIsRefused() {
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, AccessTokens(Http(ArrayDeque()), store(), { 0L }, "https://a/t").get())
    }

    /** The rotated token is on disk before the new access token is handed out. */
    @Test fun aRotatedTokenIsWrittenBeforeUse() {
        val order = ArrayList<String>()
        val dir = Files.createTempDirectory("acc")
        val s = object : Sealer {
            override fun seal(plain: ByteArray, aad: ByteArray) = plain.also { order += "stored:" + String(plain).substringAfter("\"refresh\":\"").substringBefore('"') }
            override fun open(sealed: ByteArray, aad: ByteArray) = sealed
        }
        val store = TokenStore(dir.resolve("a.bin").toFile(), s); store.save(Tokens("x", 0, "ref.1", null)); order.clear()
        val a = AccessTokens(Http(ArrayDeque(listOf(ok("acc.2", "ref.2")))), store, { 0L }, "https://a/t")
        val r = a.get(); order += "used:" + (r as ConnectedPublish.AccessResult.Token).value
        assertEquals(listOf("stored:ref.2", "used:acc.2"), order)
    }

    /** A lost response: nothing changes on disk, the call is retried, and the old token is still what is sent. */
    @Test fun aLostResponseKeepsTheStoredTokenAndRetries() {
        val s = store(); s.save(Tokens("x", 0, "ref.1", null))
        val http = Http(ArrayDeque(listOf(null, ok("acc.2", "ref.2"))))
        val a = AccessTokens(http, s, { 0L }, "https://a/t")
        assertEquals(ConnectedPublish.AccessResult.Unreachable, a.get())
        assertEquals("ref.1", s.loadRefresh())
        assertEquals(ConnectedPublish.AccessResult.Token("acc.2"), a.get())
        assertTrue(http.forms.all { it.contains("refresh_token=ref.1") })
        assertEquals("ref.2", s.loadRefresh())
    }

    /** A failed write keeps the new token in memory and stores it on the next call. */
    @Test fun aFailedWriteIsRetried() {
        var fail = true
        val dir = Files.createTempDirectory("acc")
        val sealer = object : Sealer {
            override fun seal(plain: ByteArray, aad: ByteArray): ByteArray { if (fail) throw java.io.IOException("disk"); return plain }
            override fun open(sealed: ByteArray, aad: ByteArray) = sealed
        }
        val store = TokenStore(dir.resolve("a.bin").toFile(), sealer)
        val a = AccessTokens(Http(ArrayDeque(listOf(ok("acc.2", "ref.2")))), store, { 0L }, "https://a/t")
        a.signedInWithoutStore(Tokens("acc.1", 0, "ref.1", null))
        assertEquals(ConnectedPublish.AccessResult.Token("acc.2"), a.get())
        assertEquals(null, store.loadRefresh())
        fail = false
        a.get()
        assertEquals("ref.2", store.loadRefresh())
    }

    @Test fun screenAndServiceShareOneInstance() {
        val one = AccountSession.shared { AccessTokens(Http(ArrayDeque()), store(), { 0L }, "https://a/t") }
        assertTrue(one === AccountSession.shared { error("second instance") })
    }
}
