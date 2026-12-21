package studio.conspect.cast.tv.link

import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.os.Build
import android.os.Bundle
import android.os.ParcelFileDescriptor
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyInfo
import android.security.keystore.KeyProperties
import android.util.Base64
import androidx.annotation.RequiresApi
import androidx.test.platform.app.InstrumentationRegistry
import java.security.GeneralSecurityException
import java.security.KeyFactory
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.MessageDigest
import java.security.Signature
import java.security.spec.ECGenParameterSpec
import java.security.spec.X509EncodedKeySpec
import java.util.UUID
import org.junit.Assume.assumeTrue
import org.junit.Test

/** Web b721d8a924f3929852c938f63a99a1a02b0d79e6, synthetic-only JCS bytes.
 * The fixture thumbprint is NOT the generated key's identity. This is a signing
 * primitive check, not a signed installation request, receipt, or consent UI. */
class OfflineKeyProof {
    private val runner = InstrumentationRegistry.getInstrumentation()

    @Test fun disposableSigningOnly() {
        assumeTrue(InstrumentationRegistry.getArguments().getString("offlineKey") == "b721d8a9")
        check(Build.VERSION.SDK_INT == 36 && Build.HARDWARE == "ranchu" && Build.SUPPORTED_ABIS.first() == "x86_64")
        val command = runner.uiAutomation.executeShellCommand("getprop ro.boot.qemu")
        check(ParcelFileDescriptor.AutoCloseInputStream(command).bufferedReader().use { it.readText().trim() } == "1")
        for (permission in listOf(android.Manifest.permission.CAMERA, android.Manifest.permission.RECORD_AUDIO)) {
            check(runner.targetContext.checkSelfPermission(permission) != PERMISSION_GRANTED)
        }
        val level = DisposableKeyExercise().exercise()
        runner.sendStatus(2, Bundle().apply {
            putString("offline_key", "b721d8a9,$level,opaque,verified,changed-rejected,deleted,stale-rejected")
        })
    }

}

internal class DisposableKeyExercise {
    private val runner = InstrumentationRegistry.getInstrumentation()

    private fun fixture(name: String, digest: String): ByteArray {
        val bytes = runner.context.assets.open("offline-b721d8a9/$name.json").use { it.readBytes() }
        check(Base64.encodeToString(MessageDigest.getInstance("SHA-256").digest(bytes),
            Base64.URL_SAFE or Base64.NO_PADDING or Base64.NO_WRAP) == digest)
        return bytes
    }

    @RequiresApi(31)
    fun exercise(): String {
        val proposal = fixture("proposal", "k-V4iTsdxIQTPruEEWUdBQOxHdgDd7Jc9KVTrd1Kavc")
        val decision = fixture("decision", "HbWkokDAv3HORFXKSZ_KVuWGl-3p-jMeK_DqWLgJ_18")
        val alias = "disposable-test-${UUID.randomUUID()}"
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        check(!store.containsAlias(alias))
        try {
            val generator = KeyPairGenerator.getInstance("EC", "AndroidKeyStore")
            generator.initialize(KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_SIGN)
                .setAlgorithmParameterSpec(ECGenParameterSpec("secp256r1"))
                .setDigests(KeyProperties.DIGEST_SHA256).build())
            val pair = generator.generateKeyPair()
            check(pair.private.encoded == null && pair.private.format == null)
            val info = KeyFactory.getInstance("EC", "AndroidKeyStore").getKeySpec(pair.private, KeyInfo::class.java)
            check(info.keySize == 256 && info.keystoreAlias == alias)
            val level = when (info.securityLevel) {
                KeyProperties.SECURITY_LEVEL_SOFTWARE -> "software"
                KeyProperties.SECURITY_LEVEL_TRUSTED_ENVIRONMENT -> "tee"
                KeyProperties.SECURITY_LEVEL_STRONGBOX -> "strongbox"
                else -> "unknown"
            }
            val public = KeyFactory.getInstance("EC").generatePublic(X509EncodedKeySpec(pair.public.encoded))
            fun sign(input: ByteArray) = Signature.getInstance("SHA256withECDSA").run {
                initSign(pair.private); update(input); sign()
            }
            for (input in listOf(proposal, decision)) {
                val signature = sign(input)
                fun valid(data: ByteArray) = Signature.getInstance("SHA256withECDSA").run {
                    initVerify(public); update(data); verify(signature)
                }
                check(valid(input) && !valid(input + 0.toByte()))
            }
            store.deleteEntry(alias)
            check(!store.containsAlias(alias) && store.getKey(alias, null) == null)
            try {
                sign(decision)
                error("deleted key still signs")
            } catch (_: GeneralSecurityException) {
                // A fresh signing operation using the stale handle must fail.
            }
            return level
        } finally {
            if (store.containsAlias(alias)) store.deleteEntry(alias)
        }
    }
}
