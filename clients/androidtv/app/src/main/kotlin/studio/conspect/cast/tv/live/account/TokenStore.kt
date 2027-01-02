package studio.conspect.cast.tv.live.account

import org.json.JSONObject
import java.io.File
import java.nio.ByteBuffer
import javax.crypto.Cipher
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Account tokens at rest (#1070 slice 5). Only the refresh token and its metadata are persisted; the access token
 * lives in memory. The blob is AES-256-GCM sealed under a non-exportable Android Keystore key (see
 * [KeystoreKey]), with the file name and a format version as associated data, so a copied or swapped file fails.
 *
 * Tokens are never logged: [Tokens.toString] redacts them, and nothing here writes to Logcat.
 */
internal class Tokens(val access: String, val accessExpiresAtMs: Long, val refresh: String?, val subject: String?,
                      /** When the person last signed in interactively: the server ends the chain 30 days after it. */
                      val firstAuthMs: Long? = null, val refreshRetryId: String? = null) {
    fun withFirstAuth(ms: Long?) = Tokens(access, accessExpiresAtMs, refresh, subject, ms, refreshRetryId)
    fun withSubject(sub: String?) = Tokens(access, accessExpiresAtMs, refresh, sub, firstAuthMs, refreshRetryId)
    fun withRefreshRetryId(id: String?) = Tokens(access, accessExpiresAtMs, refresh, subject, firstAuthMs, id)

    override fun toString() = "Tokens(access=<redacted>, refresh=${if (refresh == null) "none" else "<redacted>"}, " +
        "expires=$accessExpiresAtMs)"

    fun accessValid(nowMs: Long, skewMs: Long = 60_000): Boolean = nowMs + skewMs < accessExpiresAtMs

    companion object {
        /** Token endpoint response. Missing refresh token keeps [previousRefresh] (servers may omit it on refresh). */
        fun fromTokenResponse(json: String, nowMs: Long, previousRefresh: String? = null): Tokens {
            val o = JSONObject(json)
            require(o.optString("token_type").equals("Bearer", ignoreCase = true)) { "unexpected token type" }
            val access = o.getString("access_token")
            require(access.isNotEmpty())
            val expires = o.optLong("expires_in", 900).coerceIn(30, 86_400)
            val refresh = o.optString("refresh_token").takeIf { it.isNotEmpty() } ?: previousRefresh
            return Tokens(access, nowMs + expires * 1000, refresh, null)
        }
    }
}

/** Sealing primitive. Production: AES-GCM with a Keystore key. Tests: AES-GCM with a software key. */
internal interface Sealer {
    fun seal(plain: ByteArray, aad: ByteArray): ByteArray
    fun open(sealed: ByteArray, aad: ByteArray): ByteArray
}

internal class GcmSealer(private val key: () -> SecretKey) : Sealer {
    override fun seal(plain: ByteArray, aad: ByteArray): ByteArray {
        val c = Cipher.getInstance("AES/GCM/NoPadding")
        c.init(Cipher.ENCRYPT_MODE, key()) // Keystore generates the IV; never choose one ourselves.
        c.updateAAD(aad)
        val body = c.doFinal(plain)
        val iv = c.iv
        require(iv.size == 12)
        return ByteBuffer.allocate(1 + iv.size + body.size).put(1).put(iv).put(body).array()
    }

    override fun open(sealed: ByteArray, aad: ByteArray): ByteArray {
        require(sealed.size > 13 && sealed[0].toInt() == 1) { "unknown blob version" }
        val c = Cipher.getInstance("AES/GCM/NoPadding")
        c.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, sealed, 1, 12))
        c.updateAAD(aad)
        return c.doFinal(sealed, 13, sealed.size - 13)
    }
}

/**
 * Persisted refresh token. Any failure to open (key invalidated after a lock-screen change, file tampered, format
 * changed) deletes the blob and reports signed out: the user signs in again, nothing is guessed.
 */
internal class TokenStore(private val file: File, private val sealer: Sealer) {
    private val aad = "conspect-account-v1:${file.name}".toByteArray()

    @Synchronized fun save(t: Tokens) {
        val refresh = t.refresh ?: run { clear(); return }
        val json = JSONObject().put("v", 1).put("refresh", refresh).put("sub", t.subject ?: JSONObject.NULL)
            .put("auth_at", t.firstAuthMs ?: JSONObject.NULL).put("refresh_retry_id", t.refreshRetryId ?: JSONObject.NULL).toString()
        val tmp = File(file.parentFile, file.name + ".tmp")
        tmp.writeBytes(sealer.seal(json.toByteArray(Charsets.UTF_8), aad))
        check(tmp.renameTo(file)) { "could not store account" }
    }

    /** The stored refresh token, or null when signed out or unreadable. */
    fun loadRefresh(): String? = loadRefreshState()?.refresh

    @Synchronized fun loadRefreshState(): Tokens? {
        if (!file.isFile) return null
        return try {
            val o = JSONObject(String(sealer.open(file.readBytes(), aad), Charsets.UTF_8))
            require(o.getInt("v") == 1)
            val refresh = o.getString("refresh").takeIf { it.isNotEmpty() } ?: return null
            val id = if (o.isNull("refresh_retry_id")) null else o.getString("refresh_retry_id")
            Tokens("", 0, refresh, o.optString("sub").takeUnless { o.isNull("sub") },
                o.optLong("auth_at", -1).takeIf { it > 0 }, id)
        } catch (_: Exception) {
            clear()
            null
        }
    }

    /** When the stored chain was first authenticated, or null (signed out, or stored before this was recorded). */
    @Synchronized fun loadFirstAuthMs(): Long? {
        if (!file.isFile) return null
        return runCatching {
            JSONObject(String(sealer.open(file.readBytes(), aad), Charsets.UTF_8)).optLong("auth_at", -1).takeIf { it > 0 }
        }.getOrNull()
    }

    @Synchronized fun clear(): Boolean {
        file.delete()
        val tmp = File(file.parentFile, file.name + ".tmp")
        tmp.delete()
        return !file.exists() && !tmp.exists()
    }
}
