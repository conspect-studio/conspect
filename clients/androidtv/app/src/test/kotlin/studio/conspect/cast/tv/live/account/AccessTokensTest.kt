package studio.conspect.cast.tv.live.account

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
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

    @Test fun lostReplyReusesThePersistedRequestAfterRestartButNeverForTheSuccessor() {
        val s = store(); s.save(Tokens("x", 0, "ref.1", null))
        val http = Http(ArrayDeque(listOf(null, ok("acc.2", "ref.2"), ok("acc.3", "ref.3"))))
        fun restart() = AccessTokens(http, s, { 0L }, "https://a/t")
        assertEquals(ConnectedPublish.AccessResult.Unreachable, restart().get())
        assertEquals(ConnectedPublish.AccessResult.Token("acc.2"), restart().get())
        assertEquals(ConnectedPublish.AccessResult.Token("acc.3"), restart().get())
        val forms = http.forms.map(::parseForm)
        val id = forms[0].getValue("refresh_retry_id").single()
        assertTrue(id.matches(Regex("[A-Za-z0-9_-]{22}")))
        assertEquals(16, Base64Url.decode(id).size)
        assertEquals(forms[0], forms[1])
        assertEquals(listOf("ref.2"), forms[2]["refresh_token"])
        assertTrue(forms[0]["refresh_retry_id"] != forms[2]["refresh_retry_id"])
    }

    @Test fun aNewSignInDoesNotReuseTheOldGrantIdentityOrExposeItInDiagnostics() {
        val s = store()
        val oldId = "AAAAAAAAAAAAAAAAAAAAAA"
        val old = Tokens("old-access", 0, "old-refresh", null, refreshRetryId = oldId)
        s.save(old)
        val diagnostic = s.loadRefreshState().toString()
        assertFalse(diagnostic.contains(oldId))
        assertFalse(diagnostic.contains("old-refresh"))
        assertFalse(old.toString().contains("old-access"))
        val http = Http(ArrayDeque(listOf(EngineResponse(200, null, null), ok("acc.2", "ref.2"))))
        val a = AccessTokens(http, s, { 0L }, "https://a/t", "https://a/revoke")
        a.signedIn(Tokens("x", 0, "new-refresh", null))
        assertEquals(ConnectedPublish.AccessResult.Token("acc.2"), a.get())
        val form = parseForm(http.forms.last())
        assertEquals(listOf("new-refresh"), form["refresh_token"])
        assertTrue(form.getValue("refresh_retry_id").single() != oldId)
    }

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
        assertEquals(listOf("stored:ref.1", "stored:ref.2", "used:acc.2"), order)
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

    /** A failed write must not send a refresh whose retry ID cannot survive restart. */
    @Test fun aFailedWriteIsRetried() {
        var fail = true
        val dir = Files.createTempDirectory("acc")
        val sealer = object : Sealer {
            override fun seal(plain: ByteArray, aad: ByteArray): ByteArray { if (fail) throw java.io.IOException("disk"); return plain }
            override fun open(sealed: ByteArray, aad: ByteArray) = sealed
        }
        val store = TokenStore(dir.resolve("a.bin").toFile(), sealer)
        val http = Http(ArrayDeque(listOf(ok("acc.2", "ref.2"))))
        val a = AccessTokens(http, store, { 0L }, "https://a/t")
        a.signedInWithoutStore(Tokens("acc.1", 0, "ref.1", null))
        assertEquals(ConnectedPublish.AccessResult.Unreachable, a.get())
        assertTrue(http.forms.isEmpty())
        assertEquals(null, store.loadRefresh())
        fail = false
        assertEquals(ConnectedPublish.AccessResult.Token("acc.2"), a.get())
        assertEquals("ref.2", store.loadRefresh())
    }

    @Test fun aFailedSuccessorWriteWithholdsAccessUntilStorageRecovers() {
        var writes = 0
        var diskFull = true
        val sealer = object : Sealer {
            override fun seal(plain: ByteArray, aad: ByteArray): ByteArray {
                if (++writes >= 2 && diskFull) throw java.io.IOException("disk")
                return plain
            }
            override fun open(sealed: ByteArray, aad: ByteArray) = sealed
        }
        val s = TokenStore(Files.createTempDirectory("rotation").resolve("a.bin").toFile(), sealer)
        val http = Http(ArrayDeque(listOf(ok("acc.2", "ref.2"))))
        val a = AccessTokens(http, s, { 0L }, "https://a/t")
        a.signedInWithoutStore(Tokens("acc.1", 0, "ref.1", null))
        assertEquals(ConnectedPublish.AccessResult.Unreachable, a.get())
        assertEquals(ConnectedPublish.AccessResult.Unreachable, a.get(linkBad = true))
        assertEquals("ref.1", s.loadRefresh())
        assertEquals(parseForm(http.forms.single()).getValue("refresh_retry_id").single(), s.loadRefreshState()?.refreshRetryId)
        diskFull = false
        assertEquals(ConnectedPublish.AccessResult.Token("acc.2"), a.get())
        assertEquals("ref.2", s.loadRefresh())
        assertNull(s.loadRefreshState()?.refreshRetryId)
        assertEquals(1, http.forms.size)
    }

    @Test fun screenAndServiceShareOneInstance() {
        val one = AccountSession.shared { AccessTokens(Http(ArrayDeque()), store(), { 0L }, "https://a/t") }
        assertTrue(one === AccountSession.shared { error("second instance") })
    }

    /** web#882: no refresh while the token still works and the link is known bad; none at all while it is valid. */
    @Test fun refreshOnlyWhenNeededAndNotOnABadLinkWhileTheTokenWorks() {
        var now = 0L
        val http = Http(ArrayDeque(listOf(ok("acc.2", "ref.2"))))
        val a = AccessTokens(http, store(), { now }, "https://a/t")
        a.signedIn(Tokens("acc.1", 900_000, "ref.1", null))
        now = 500_000
        assertEquals(ConnectedPublish.AccessResult.Token("acc.1"), a.get())
        now = 870_000 // inside the 60 s early-refresh window, still valid
        assertEquals(ConnectedPublish.AccessResult.Token("acc.1"), a.get(linkBad = true))
        assertTrue(http.forms.isEmpty())
        assertEquals(ConnectedPublish.AccessResult.Token("acc.2"), a.get(linkBad = false))
        assertEquals(1, http.forms.size)
    }

    @Test fun theChainStartIsRecordedAtSignInAndSurvivesRefreshAndRestart() {
        var now = 1_000L
        val st = store()
        val a = AccessTokens(Http(ArrayDeque(listOf(ok("acc.2", "ref.2")))), st, { now }, "https://a/t")
        a.signedIn(Tokens("acc.1", 0, "ref.1", null))
        now = 2_000; a.get()
        assertEquals(1_000L, st.loadFirstAuthMs())
        val restarted = AccessTokens(Http(ArrayDeque()), st, { 1_000L + 26L * 86_400_000 }, "https://a/t")
        restarted.refreshChainSnapshot()
        val c = checkNotNull(restarted.chain())
        assertEquals(4L, c.daysLeft); assertTrue(c.warn); assertFalse(c.nearForGoLive)
        assertEquals("Sign in again within 4 days to keep connecting to the studio.", c.text)
    }

    @Test fun aRefusedChainAtTheDeadlineRecoversWithANewInteractiveSignIn() {
        val first = 1_000L
        val deadline = first + 30L * 86_400_000L
        var now = deadline - 1
        val st = store()
        st.save(Tokens("expired", 0, "old-refresh", null, first))
        val http = Http(ArrayDeque(listOf(EngineResponse(400, """{"error":"invalid_grant"}""", null))))
        fun restart() = AccessTokens(http, st, { now }, "https://a/t").also { it.refreshChainSnapshot() }
        val a = restart()
        assertEquals(1L, a.chain()?.daysLeft)
        now = deadline
        assertEquals(0L, a.chain()?.daysLeft)
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, a.get())
        assertNull(st.loadRefresh())
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, restart().get())
        assertEquals(1, http.forms.size)
        a.signedIn(Tokens("fresh-access", now + 900_000, "fresh-refresh", null, now))
        assertEquals(30L, restart().chain()?.daysLeft)
        assertEquals("fresh-refresh", st.loadRefresh())
        assertEquals(ConnectedPublish.AccessResult.Token("fresh-access"), a.get())
        assertEquals(1, http.forms.size)
    }

    @Test fun signOutAlsoClearsTheSharedAccessTokenAndCannotRefreshIt() {
        val st = store()
        val http = Http(ArrayDeque())
        val a = AccessTokens(http, st, { 1L }, "https://a/t")
        a.signedIn(Tokens("cached", 900_000, "old-refresh", null))
        assertEquals(ConnectedPublish.AccessResult.Token("cached"), a.get())
        assertTrue(a.signOut())
        assertNull(a.chain())
        assertNull(st.loadRefresh())
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, a.get(linkBad = true))
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, AccessTokens(http, st).get())
        assertTrue(http.forms.isEmpty())
        a.signedIn(Tokens("fresh", 900_000, "new-refresh", null))
        assertEquals(ConnectedPublish.AccessResult.Token("fresh"), a.get())
    }

    @Test fun rejectedCachedAccessIsInvalidatedWithoutClearingRefreshChainAndCannotEraseRotation() {
        val st = store()
        val a = AccessTokens(Http(ArrayDeque()), st, { 1L }, "https://a/t")
        a.signedIn(Tokens("old-access", 900_000, "refresh", null))
        a.rejectAccessToken("not-the-current-token")
        assertEquals(ConnectedPublish.AccessResult.Token("old-access"), a.get())
        a.rejectAccessToken("old-access")
        assertEquals(ConnectedPublish.AccessResult.Unreachable, a.get())
        assertEquals("refresh", st.loadRefresh())
        a.signedIn(Tokens("new-access", 900_000, "new-refresh", null))
        a.rejectAccessToken("old-access")
        assertEquals(ConnectedPublish.AccessResult.Token("new-access"), a.get())
        assertEquals("new-refresh", st.loadRefresh())
    }

    @Test fun chainSnapshotIsNonBlockingAndReflectsBackgroundLifecycleUpdates() {
        val st = store()
        var now = 1_000L + 26L * 86_400_000
        st.save(Tokens("", 0, "refresh", null, 1_000L))
        val a = AccessTokens(Http(ArrayDeque()), st, { now }, "https://a/t")
        assertNull(a.chain())
        a.publishCachedChainSnapshot()
        assertNull(a.chain())
        a.refreshChainSnapshot()
        assertEquals(4L, a.chain()?.daysLeft)
        now = 1_000L + 29L * 86_400_000
        assertEquals(1L, a.chain()?.daysLeft)
        assertTrue(a.chain()?.warn == true)
        now = 1_000L + 30L * 86_400_000
        assertEquals(0L, a.chain()?.daysLeft)
        assertTrue(a.chain()?.nearForGoLive == true)
        a.signedIn(Tokens("new", 900_000, "new-refresh", null, 1_000L))
        assertEquals(0L, a.chain()?.daysLeft)
        assertTrue(a.signOut())
        assertNull(a.chain())
    }

    @Test fun incompleteSignOutIsReportedAndCanBeRetried() {
        val root = Files.createTempDirectory("signout")
        val st = TokenStore(root.resolve("account.bin").toFile(), plain)
        val http = Http(ArrayDeque())
        val a = AccessTokens(http, st, { 1L }, "https://a/t")
        a.signedIn(Tokens("cached", 900_000, "old-refresh", null))
        val busy = Files.createDirectory(root.resolve("account.bin.tmp"))
        val child = Files.createFile(busy.resolve("busy"))
        assertTrue(!a.signOut())
        assertNull(a.startupAccess())
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, a.get())
        assertTrue(http.forms.isEmpty())
        Files.delete(child)
        assertTrue(a.signOut())
        assertEquals(ConnectedPublish.AccessResult.RefreshRefused, a.startupAccess())
    }

    @Test fun chainAgeThresholds() {
        val d = 86_400_000L
        assertNull(ChainAge.status(0, 20 * d).text)
        assertTrue(ChainAge.status(0, 28 * d + 1).nearForGoLive)
        assertEquals(0L, ChainAge.status(0, 31 * d).daysLeft)
        assertEquals("Sign in again to keep connecting to the studio.", ChainAge.status(0, 31 * d).text)
    }

    /** Re-login: new tokens stored first, then the old refresh token revoked once; never retried, even if it fails. */
    @Test fun reLoginStoresTheNewTokensThenRevokesTheOldOnceWithoutRetry() {
        val st = store(); st.save(Tokens("x", 0, "ref.old", null))
        val calls = ArrayList<String>()
        val http = object : EngineHttp {
            override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse {
                calls += "$url stored=${st.loadRefresh()} ${body.orEmpty()}"
                throw java.io.IOException("lost")
            }
        }
        val a = AccessTokens(http, st, { 0L }, "https://a/t", "https://a/revoke")
        assertTrue(a.signedIn(Tokens("acc.new", 900_000, "ref.new", null)))
        assertEquals(1, calls.size)
        assertTrue(calls[0], calls[0].startsWith("https://a/revoke stored=ref.new ") && "token=ref.old" in calls[0])
        a.get(); a.get()
        assertEquals("never retried", 1, calls.size)
    }

    @Test fun noRevokeWhenTheNewTokensCouldNotBeStored() {
        val dir = Files.createTempDirectory("acc")
        var fail = false
        val sealer = object : Sealer {
            override fun seal(plain: ByteArray, aad: ByteArray): ByteArray { if (fail) throw java.io.IOException("disk"); return plain }
            override fun open(sealed: ByteArray, aad: ByteArray) = sealed
        }
        val st = TokenStore(dir.resolve("a.bin").toFile(), sealer); st.save(Tokens("x", 0, "ref.old", null)); fail = true
        val http = Http(ArrayDeque())
        val account = AccessTokens(http, st, { 0L }, "https://a/t", "https://a/revoke")
        assertFalse(account.signedIn(Tokens("acc.new", 900_000, "ref.new", null)))
        assertEquals("ref.old", st.loadRefresh())
        assertTrue(http.forms.isEmpty())
    }
}
