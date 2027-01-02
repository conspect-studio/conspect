package studio.conspect.cast.tv.live.account

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.io.File
import java.security.KeyStore
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey

/** A non-exportable AES-256 key in the Android Keystore, used only for the account token blob. */
internal object KeystoreKey {
    private const val ALIAS = "conspect-account-tokens-v1"

    fun get(): SecretKey {
        val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (ks.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        gen.init(KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .setRandomizedEncryptionRequired(true)
            .build())
        return gen.generateKey()
    }

    /** The store the app uses: under noBackupFilesDir, so no cloud or device-transfer backup ever carries it. */
    fun store(context: Context): TokenStore =
        TokenStore(File(context.noBackupFilesDir, "account.bin"), GcmSealer(::get))
}
