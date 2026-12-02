package studio.conspect.cast.tv

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.math.BigInteger
import java.net.URI
import java.security.AlgorithmParameters
import java.security.KeyFactory
import java.security.KeyPair
import java.security.KeyPairGenerator
import java.security.interfaces.ECPublicKey
import java.security.MessageDigest
import java.security.Signature
import java.security.spec.ECGenParameterSpec
import java.security.spec.ECParameterSpec
import java.security.spec.ECPoint
import java.security.spec.ECPublicKeySpec
import java.util.Base64

/**
 * ADR-0115 slice 0: the app consumes the shared contract fixtures in docs/contracts/android-app/v1.
 * The verifier below is a reference model of the server rules (RFC 9449), used to prove the fixtures are
 * internally consistent; it is not shipped in the app.
 */
class ContractFixturesTest {
    private val dir: File = generateSequence(File("").absoluteFile) { it.parentFile }
        .map { File(it, "docs/contracts/android-app/v1") }
        .first { it.isDirectory }

    private fun json(name: String) = JSONObject(File(dir, name).readText())
    private fun b64(s: String): ByteArray = Base64.getUrlDecoder().decode(s)
    private fun b64(bytes: ByteArray): String = Base64.getUrlEncoder().withoutPadding().encodeToString(bytes)

    private fun ephemeralKey(): KeyPair = KeyPairGenerator.getInstance("EC").apply {
        initialize(ECGenParameterSpec("secp256r1"))
    }.generateKeyPair()

    private fun jwk(key: ECPublicKey): JSONObject {
        fun coordinate(value: BigInteger) = b64(value.toByteArray().let { bytes ->
            if (bytes.size > 32) bytes.copyOfRange(bytes.size - 32, bytes.size)
            else ByteArray(32 - bytes.size) + bytes
        })
        return JSONObject().put("kty", "EC").put("crv", "P-256")
            .put("x", coordinate(key.w.affineX)).put("y", coordinate(key.w.affineY))
    }

    private fun materialize(case: JSONObject, now: Long, key: KeyPair, replayJti: String): JSONObject {
        val reference = case.optString("dpop")
        if (!reference.startsWith("dpop-ref:")) return JSONObject(case.toString())
        val id = case.getString("id")
        val signingKey = if (id == "android-wrong-key-for-token") ephemeralKey() else key
        val header = JSONObject().put("typ", "dpop+jwt")
            .put("alg", if (id == "android-alg-none") "none" else "ES256")
            .put("jwk", jwk(signingKey.public as ECPublicKey))
        val request = JSONObject(case.getJSONObject("request").toString())
        if (request.has("accessTokenCnfJkt") && id != "android-wrong-key-for-token") {
            val bindingKey = jwk(key.public as ECPublicKey)
            val canonical = """{"crv":"${bindingKey.getString("crv")}","kty":"${bindingKey.getString("kty")}","x":"${bindingKey.getString("x")}","y":"${bindingKey.getString("y")}"}"""
            val thumb = b64(MessageDigest.getInstance("SHA-256").digest(canonical.toByteArray()))
            request.put("accessTokenCnfJkt", thumb)
        }
        val claims = JSONObject()
            .put("htm", request.optString("method"))
            .put("htu", request.optString("url"))
            .put("iat", now)
            .put("jti", if (id == "android-replayed-jti") replayJti else id)
        if (id == "android-htu-ignores-query") claims.put("htu", URI(request.getString("url")).let { "${it.scheme}://${it.rawAuthority}${it.rawPath}" })
        if (request.has("accessToken") && id != "android-resource-missing-ath") {
            claims.put("ath", b64(MessageDigest.getInstance("SHA-256").digest(request.getString("accessToken").toByteArray())))
        }
        when (id) {
            "android-htu-wrong-path" -> claims.put("htu", "https://api.conspect.example/v1/app/other")
            "android-encoded-separator" -> claims.put("htu", "https://api.conspect.example/v1/app/me/grants")
            "android-stale-iat" -> claims.put("iat", now - 600)
            "android-wrong-htm" -> claims.put("htm", "GET")
            "android-wrong-htu" -> claims.put("htu", "https://other.conspect.example/v1/oauth/token")
            "android-private-jwk" -> header.getJSONObject("jwk").put("d", "not-a-real-private-scalar")
            "android-wrong-typ" -> header.put("typ", "JWT")
        }
        val input = "${b64(header.toString().toByteArray())}.${b64(claims.toString().toByteArray())}"
        val signature = Signature.getInstance("SHA256withECDSAinP1363Format").run {
            initSign(signingKey.private)
            update(input.toByteArray())
            sign()
        }
        if (id == "android-bad-signature") signature[0] = (signature[0].toInt() xor 1).toByte()
        val proof = "$input.${b64(signature)}"
        return JSONObject(case.toString()).put("request", request).put("dpop", proof)
    }

    private fun thumbprint(jwk: JSONObject): String {
        val canonical = """{"crv":"${jwk.getString("crv")}","kty":"${jwk.getString("kty")}","x":"${jwk.getString("x")}","y":"${jwk.getString("y")}"}"""
        return Base64.getUrlEncoder().withoutPadding()
            .encodeToString(MessageDigest.getInstance("SHA-256").digest(canonical.toByteArray()))
    }

    private class Verifier(private val doc: JSONObject) {
        private fun thumbprint(jwk: JSONObject): String {
        val canonical = """{"crv":"${jwk.getString("crv")}","kty":"${jwk.getString("kty")}","x":"${jwk.getString("x")}","y":"${jwk.getString("y")}"}"""
            return Base64.getUrlEncoder().withoutPadding()
                .encodeToString(MessageDigest.getInstance("SHA-256").digest(canonical.toByteArray()))
        }

        private val seen = HashSet<String>()
        private val profiles = doc.getJSONObject("profiles")
        private val now = doc.getJSONObject("verifierClock").getLong("now")
        private val skew = doc.getJSONObject("verifierClock").getLong("maxSkewSeconds")

        /** Any malformed input is a rejection, never an exception. */
        fun accept(case: JSONObject): Boolean = try {
            check(case)
        } catch (e: Exception) {
            false
        }

        private fun check(case: JSONObject): Boolean {
            val profile = profiles.optJSONObject(case.getString("proofProfile")) ?: return false
            if (profile.getString("state") != "enabled") return false
            val req = case.getJSONObject("request")
            if (req.optString("authorizationScheme", "DPoP") != "DPoP") return false
            val proof = if (case.isNull("dpop")) return false else case.getString("dpop")
            val parts = proof.split(".")
            if (parts.size != 3 || parts[2].isEmpty()) return false
            val header = JSONObject(String(Base64.getUrlDecoder().decode(parts[0])))
            val claims = JSONObject(String(Base64.getUrlDecoder().decode(parts[1])))
            if (header.optString("typ") != "dpop+jwt" || header.optString("alg") != profile.getString("alg")) return false
            val jwk = header.getJSONObject("jwk")
            if (jwk.has("d") || jwk.optString("kty") != "EC" || jwk.optString("crv") != profile.getString("crv")) return false
            if (!verifyEs256(jwk, "${parts[0]}.${parts[1]}", Base64.getUrlDecoder().decode(parts[2]))) return false
            if (claims.optString("htm") != req.getString("method")) return false
            // RFC 9449 section 4.3: compare scheme, authority and path; ignore query and fragment on both sides.
            if (htuBase(claims.optString("htu")) != htuBase(req.getString("url"))) return false
            val iat = claims.opt("iat") as? Number ?: return false
            if (iat !is Int && iat !is Long) return false
            val iatL = iat.toLong()
            if (iatL < now - skew || iatL > now + skew) return false
            if (req.has("accessToken")) {
                val ath = Base64.getUrlEncoder().withoutPadding().encodeToString(
                    MessageDigest.getInstance("SHA-256").digest(req.getString("accessToken").toByteArray()),
                )
                if (claims.optString("ath") != ath) return false
                // The proof key must be the key the access token is bound to (RFC 9449 section 6).
                if (thumbprint(jwk) != req.getString("accessTokenCnfJkt")) return false
            }
            return seen.add(claims.getString("jti"))
        }

        // Raw (still percent-encoded) path: %2F must never compare equal to a literal '/'.
        private fun htuBase(u: String): String = URI(u).normalize().let {
            "${it.scheme?.lowercase()}://${it.rawAuthority?.lowercase()}${it.rawPath}"
        }

        private fun verifyEs256(jwk: JSONObject, input: String, raw: ByteArray): Boolean {
            if (raw.size != 64) return false
            val params = AlgorithmParameters.getInstance("EC").apply { init(ECGenParameterSpec("secp256r1")) }
                .getParameterSpec(ECParameterSpec::class.java)
            val point = ECPoint(
                BigInteger(1, Base64.getUrlDecoder().decode(jwk.getString("x"))),
                BigInteger(1, Base64.getUrlDecoder().decode(jwk.getString("y"))),
            )
            val key = KeyFactory.getInstance("EC").generatePublic(ECPublicKeySpec(point, params))
            return Signature.getInstance("SHA256withECDSAinP1363Format").run {
                initVerify(key)
                update(input.toByteArray())
                verify(raw)
            }
        }
    }

    @Test fun dpopVectorsMatchTheirExpectation() {
        val doc = json("dpop-proofs.json")
        val verifier = Verifier(doc)
        val cases = doc.getJSONArray("cases")
        assertTrue(cases.length() >= 10)
        var firstProof: String? = null
        for (i in 0 until cases.length()) {
            val c = cases.getJSONObject(i)
            val expected = c.getString("expect") == "accept"
            val key = ephemeralKey()
            val now = doc.getJSONObject("verifierClock").getLong("now")
            val proofCase = if (c.getString("id") == "android-replayed-jti") {
                JSONObject(c.toString()).put("dpop", firstProof)
            } else {
                materialize(c, now, key, "android-device-authorization").also {
                    if (c.getString("id") == "android-device-authorization") firstProof = it.getString("dpop")
                }
            }
            assertEquals(c.getString("id") + ": " + c.getString("reason"), expected, verifier.accept(proofCase))
        }
    }

    @Test fun malformedProofIsRejectedNotThrown() {
        val doc = json("dpop-proofs.json")
        val base = doc.getJSONArray("cases").getJSONObject(0)
        for (bad in listOf("x.y.z", "%%%.e30.AA", "")) {
            assertEquals(bad, false, Verifier(doc).accept(JSONObject(base.toString()).put("dpop", bad)))
        }
    }

    @Test fun jktIsTheRfc7638ThumbprintOfThePublishedKey() {
        val doc = json("dpop-proofs.json")
        val jwk = doc.getJSONObject("publicJwk")
        assertTrue("fixture must not carry a private key", !jwk.has("d"))
        val canonical = """{"crv":"${jwk.getString("crv")}","kty":"${jwk.getString("kty")}","x":"${jwk.getString("x")}","y":"${jwk.getString("y")}"}"""
        val thumb = Base64.getUrlEncoder().withoutPadding()
            .encodeToString(MessageDigest.getInstance("SHA-256").digest(canonical.toByteArray()))
        assertEquals("published public JWK thumbprint", thumb, thumbprint(jwk))
        assertEquals("tizen-p256 stays reserved and disabled", "reserved-disabled",
            doc.getJSONObject("profiles").getJSONObject("tizen-p256").getString("state"))
    }

    @Test fun stateMachineIsClosedAndReachable() {
        val sm = json("app-state-machine.json")
        val states = sm.getJSONArray("states").let { a -> (0 until a.length()).map { a.getString(it) }.toSet() }
        val transitions: JSONArray = sm.getJSONArray("transitions")
        val edges = (0 until transitions.length()).map { transitions.getJSONObject(it) }
        edges.forEach {
            assertTrue(it.toString(), it.getString("from") in states && it.getString("to") in states)
        }
        val reached = mutableSetOf(sm.getString("initial"))
        var grew = true
        while (grew) {
            grew = edges.filter { it.getString("from") in reached }.map { it.getString("to") }.any { reached.add(it) }
        }
        assertEquals(states, reached)
        val forbidden = sm.getJSONArray("forbidden")
        for (i in 0 until forbidden.length()) {
            val f = forbidden.getJSONObject(i)
            assertTrue(f.toString(), edges.none { it.getString("from") == f.getString("from") && it.getString("event") == f.getString("event") })
        }
        // Every linked state can always be forgotten locally (offline included).
        for (s in states - "unlinked" - "pending") {
            assertTrue(s, edges.any { it.getString("from") == s && it.getString("event") == "local_forget" && it.getString("to") == "unlinked" })
        }
    }
}
