package studio.conspect.cast.tv.live

import java.security.MessageDigest
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLSocketFactory
import javax.net.ssl.X509TrustManager

/**
 * Test-only trust anchor for the CI receiver's self-signed certificate: the leaf must have this SHA-256 (of its
 * DER encoding, the same value the QUIC side pins as serverCertificateHashes). Lives in androidTest; never shipped.
 */
internal object PinnedTls {
    fun factory(sha256Hex: String): SSLSocketFactory {
        val want = sha256Hex.lowercase()
        require(want.matches(Regex("[0-9a-f]{64}"))) { "bad pin" }
        val tm = object : X509TrustManager {
            override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?) =
                throw CertificateException("no client certs")
            override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?) {
                val leaf = chain?.firstOrNull() ?: throw CertificateException("empty chain")
                leaf.checkValidity()
                val got = MessageDigest.getInstance("SHA-256").digest(leaf.encoded).joinToString("") { "%02x".format(it) }
                if (got != want) throw CertificateException("certificate does not match the test pin")
            }
            override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
        }
        return SSLContext.getInstance("TLS").apply { init(null, arrayOf(tm), null) }.socketFactory
    }
}
