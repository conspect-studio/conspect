package studio.conspect.cast.tv.live.account

import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.security.SecureRandom
import javax.crypto.KeyGenerator

class AccountTest {
    @get:Rule val tmp = TemporaryFolder()

    @Test fun rfc7636AppendixBVector() {
        assertEquals("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
            PkceRequest.challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"))
    }

    @Test fun createdVerifierIsValidAndFresh() {
        val a = PkceRequest.create(); val b = PkceRequest.create()
        assertEquals(43, a.verifier.length)
        assertNotEquals(a.verifier, b.verifier); assertNotEquals(a.state, b.state)
        assertEquals(PkceRequest.challenge(a.verifier), a.challenge)
        assertThrows(IllegalArgumentException::class.java) { PkceRequest.challenge("short") }
        assertThrows(IllegalArgumentException::class.java) { PkceRequest.challenge("a".repeat(42) + "+") }
    }

    @Test fun authorizeUrlCarriesExactlyTheContractFields() {
        val p = PkceRequest("v".repeat(43), "CH", "ST")
        val url = p.authorizeUrl()
        assertTrue(url.startsWith("https://auth.conspect.studio/api/auth/oauth2/authorize?"))
        val q = parseForm(url.substringAfter('?'))
        assertEquals(mapOf("response_type" to listOf("code"), "client_id" to listOf("studio.conspect.cast.tv"),
            "redirect_uri" to listOf("studio.conspect.cast.tv:/oauth2/callback"),
            "scope" to listOf("openid offline_access account:fleet:read"), "state" to listOf("ST"),
            "code_challenge" to listOf("CH"), "code_challenge_method" to listOf("S256"), "prompt" to listOf("login")), q)
        assertFalse(url.contains(' '))
    }

    @Test fun redirectIsValidatedStrictly() {
        val p = PkceRequest("v".repeat(43), "CH", "ST")
        assertEquals("abc", p.codeFrom("studio.conspect.cast.tv:/oauth2/callback?code=abc&state=ST").getOrThrow())
        for (bad in listOf(
            "studio.conspect.cast.tv:/oauth2/callback?code=abc&state=XX",
            "studio.conspect.cast.tv:/oauth2/callback?code=abc",
            "studio.conspect.cast.tv:/oauth2/callback?code=abc&state=ST&state=ST",
            "studio.conspect.cast.tv:/oauth2/callback?state=ST",
            "studio.conspect.cast.tv:/other?code=abc&state=ST",
            "https://evil.example/oauth2/callback?code=abc&state=ST",
        )) assertTrue(bad, p.codeFrom(bad).isFailure)
        val denied = p.codeFrom("studio.conspect.cast.tv:/oauth2/callback?error=access_denied&state=ST")
        assertEquals("access_denied", (denied.exceptionOrNull() as OAuthError).code)
    }

    @Test fun tokenAndRefreshFormsMatchTheContract() {
        val p = PkceRequest("v".repeat(43), "CH", "ST")
        assertEquals(mapOf("grant_type" to listOf("authorization_code"), "code" to listOf("c/1"),
            "redirect_uri" to listOf("studio.conspect.cast.tv:/oauth2/callback"),
            "client_id" to listOf("studio.conspect.cast.tv"), "code_verifier" to listOf("v".repeat(43))),
            parseForm(p.tokenForm("c/1")))
        assertEquals(listOf("refresh_token"), parseForm(refreshForm("r")).getValue("grant_type"))
        assertEquals(listOf("t"), parseForm(revokeForm("t")).getValue("token"))
    }

    @Test fun tokenResponseParsingKeepsRotatedRefreshAndRedacts() {
        val t = Tokens.fromTokenResponse("""{"token_type":"Bearer","access_token":"AT","expires_in":900,"refresh_token":"RT2"}""", 1_000)
        assertEquals(901_000L, t.accessExpiresAtMs)
        assertEquals("RT2", t.refresh)
        assertTrue(t.accessValid(800_000)); assertFalse(t.accessValid(850_000))
        val kept = Tokens.fromTokenResponse("""{"token_type":"bearer","access_token":"AT"}""", 0, previousRefresh = "RT1")
        assertEquals("RT1", kept.refresh)
        assertFalse(t.toString().contains("AT")); assertFalse(t.toString().contains("RT2"))
        assertThrows(Exception::class.java) { Tokens.fromTokenResponse("""{"token_type":"mac","access_token":"x"}""", 0) }
    }

    private fun softwareSealer(): GcmSealer {
        val key = KeyGenerator.getInstance("AES").apply { init(256, SecureRandom()) }.generateKey()
        return GcmSealer { key }
    }

    @Test fun storeRoundTripsOnlyTheRefreshTokenEncrypted() {
        val f = tmp.newFile("account.bin").also { it.delete() }
        val s = TokenStore(f, softwareSealer())
        assertNull(s.loadRefresh())
        s.save(Tokens("ACCESS-SECRET", 0, "REFRESH-SECRET", null))
        val raw = String(f.readBytes(), Charsets.ISO_8859_1)
        assertFalse(raw.contains("REFRESH-SECRET")); assertFalse(raw.contains("ACCESS-SECRET"))
        assertEquals("REFRESH-SECRET", s.loadRefresh())
        s.clear()
        assertNull(s.loadRefresh()); assertFalse(f.exists())
    }

    @Test fun tamperedRenamedOrForeignBlobsSignOut() {
        val sealer = softwareSealer()
        val f = tmp.newFile("account.bin")
        val s = TokenStore(f, sealer)
        s.save(Tokens("a", 0, "r", null))
        val bytes = f.readBytes()
        bytes[bytes.size - 1] = (bytes[bytes.size - 1].toInt() xor 1).toByte()
        f.writeBytes(bytes)
        assertNull(s.loadRefresh()); assertFalse(f.exists())
        // Same key, other file name: associated data differs, so it does not open.
        s.save(Tokens("a", 0, "r", null))
        val other = tmp.newFile("other.bin"); other.writeBytes(f.readBytes())
        assertNull(TokenStore(other, sealer).loadRefresh())
        // Another key (Keystore key invalidated): signed out, file removed.
        s.save(Tokens("a", 0, "r", null))
        assertNull(TokenStore(f, softwareSealer()).loadRefresh()); assertFalse(f.exists())
    }

    @Test fun savingWithoutRefreshClears() {
        val f = tmp.newFile("account.bin")
        val s = TokenStore(f, softwareSealer())
        s.save(Tokens("a", 0, "r", null))
        s.save(Tokens("a", 0, null, null))
        assertNull(s.loadRefresh())
    }
}
