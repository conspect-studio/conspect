package studio.conspect.cast.tv

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.math.BigInteger
import java.security.AlgorithmParameters
import java.security.KeyFactory
import java.security.MessageDigest
import java.security.PublicKey
import java.security.Signature
import java.security.spec.ECGenParameterSpec
import java.security.spec.ECParameterSpec
import java.security.spec.ECPoint
import java.security.spec.ECPublicKeySpec
import java.util.Base64

/**
 * Proposed, non-live P-256 vectors (docs/contracts/android-app/v1/p256-proposed-vectors.json). The fixture was
 * generated off-device by a throwaway software key, NOT the Android Keystore; this test only proves the public
 * vector is internally consistent under a reference verifier. Endpoint and issuer are not accepted.
 */
class ProposedP256VectorsTest {
    private val doc = JSONObject(
        generateSequence(File("").absoluteFile) { it.parentFile }
            .map { File(it, "docs/contracts/android-app/v1/p256-proposed-vectors.json") }
            .first { it.isFile }.readText(),
    )
    private val enc = Base64.getUrlEncoder().withoutPadding()
    private val dec = Base64.getUrlDecoder()
    private fun sha(b: ByteArray) = MessageDigest.getInstance("SHA-256").digest(b)
    private val jwk = doc.getJSONObject("publicJwk")
    private val input = doc.getString("signingInput")
    private val sig = doc.getJSONObject("signature")

    private fun publicKey(): PublicKey {
        val params = AlgorithmParameters.getInstance("EC").apply { init(ECGenParameterSpec("secp256r1")) }
            .getParameterSpec(ECParameterSpec::class.java)
        val point = ECPoint(BigInteger(1, dec.decode(jwk.getString("x"))), BigInteger(1, dec.decode(jwk.getString("y"))))
        return KeyFactory.getInstance("EC").generatePublic(ECPublicKeySpec(point, params))
    }

    private fun verify(algorithm: String, signature: ByteArray, signed: String = input) = try {
        Signature.getInstance(algorithm).run { initVerify(publicKey()); update(signed.toByteArray()); verify(signature) }
    } catch (e: Exception) { false }

    private fun claims() = JSONObject(String(dec.decode(input.split(".")[1])))

    /** Full reference check: signature + claims against the (possibly mutated) expectations. */
    private fun accept(proposal: String, nonce: String, token: String, raw: ByteArray): Boolean {
        val c = claims()
        return raw.size == 64 && verify("SHA256withECDSAinP1363Format", raw) &&
            c.getLong("iat") == doc.getJSONObject("fixedClock").getLong("now") &&
            c.getString("htu").startsWith(doc.getString("demoOrigin") + "/") &&
            c.getString("nonce") == nonce &&
            c.getString("ath") == enc.encodeToString(sha(token.toByteArray())) &&
            c.getString("proposal_sha256") == enc.encodeToString(sha(proposal.toByteArray()))
    }

    private val proposal get() = doc.getJSONObject("proposal").getString("text")
    private val rawSig get() = dec.decode(sig.getString("rawB64u"))

    @Test fun thumbprintAndProposalDigestMatchFixtureFields() {
        val canonical = """{"crv":"P-256","kty":"EC","x":"${jwk.getString("x")}","y":"${jwk.getString("y")}"}"""
        assertEquals(doc.getString("jwkThumbprintRfc7638"), enc.encodeToString(sha(canonical.toByteArray())))
        val p = doc.getJSONObject("proposal")
        assertEquals(p.getString("sha256B64u"), enc.encodeToString(sha(proposal.toByteArray())))
        assertEquals(p.getString("sha256Hex"), sha(proposal.toByteArray()).joinToString("") { "%02x".format(it) })
        assertFalse(jwk.has("d"))
        assertTrue(doc.getString("status").contains("NOT accepted"))
    }

    /** Independent raw r||s to DER conversion: SEQUENCE of two minimal positive INTEGERs. */
    private fun rawToDer(raw: ByteArray): ByteArray {
        fun int(b: ByteArray): ByteArray {
            var i = 0
            while (i < b.size - 1 && b[i].toInt() == 0) i++
            var v = b.copyOfRange(i, b.size)
            if (v[0].toInt() and 0x80 != 0) v = byteArrayOf(0) + v
            return byteArrayOf(2, v.size.toByte()) + v
        }
        val body = int(raw.copyOfRange(0, 32)) + int(raw.copyOfRange(32, 64))
        return byteArrayOf(0x30, body.size.toByte()) + body
    }

    @Test fun rawFixedWidthAndDerAreTheSameSignature() {
        assertEquals(64, rawSig.size)
        assertTrue(verify("SHA256withECDSAinP1363Format", rawSig))
        val der = dec.decode(sig.getString("derB64u"))
        assertEquals(0x30, der[0].toInt())
        assertTrue(verify("SHA256withECDSA", der))
        assertTrue("DER must be byte-for-byte the conversion of raw", rawToDer(rawSig).contentEquals(der))
        assertFalse("DER must not verify as raw", verify("SHA256withECDSAinP1363Format", der))
    }

    @Test fun positiveVectorAccepted() {
        assertTrue(accept(proposal, doc.getString("proposedNonce"), doc.getString("accessTokenForAth"), rawSig))
    }

    @Test fun negativeVectorsRejected() {
        val nonce = doc.getString("proposedNonce")
        val token = doc.getString("accessTokenForAth")
        assertFalse("changed proposal bytes", accept(proposal + "x", nonce, token, rawSig))
        assertFalse("wrong nonce", accept(proposal, "proposed-nonce-0002", token, rawSig))
        assertFalse("wrong ath", accept(proposal, nonce, token + "x", rawSig))
        assertFalse("flipped bit", accept(proposal, nonce, token, rawSig.copyOf().also { it[63] = (it[63].toInt() xor 1).toByte() }))
        // changed digest claim with the original signature: the signature no longer covers the signing input
        val parts = input.split(".")
        val c = claims().put("proposal_sha256", enc.encodeToString(sha((proposal + "x").toByteArray())))
        val forged = parts[0] + "." + enc.encodeToString(c.toString().toByteArray())
        assertFalse(verify("SHA256withECDSAinP1363Format", rawSig, forged))
        val negatives = doc.getJSONArray("negative")
        val ids = (0 until negatives.length()).map { negatives.getJSONObject(it).getString("id") }
        assertEquals(
            listOf("changed-proposal-bytes", "changed-digest-claim", "wrong-nonce", "wrong-ath", "flipped-signature-bit"),
            ids,
        )
        for (i in 0 until negatives.length()) assertEquals(ids[i], "reject", negatives.getJSONObject(i).getString("expect"))
    }
}
