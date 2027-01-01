package studio.conspect.cast.tv

import androidx.test.ext.junit.runners.AndroidJUnit4
import io.github.thibaultbee.srtdroid.core.enums.ErrorType
import io.github.thibaultbee.srtdroid.core.enums.SockOpt
import io.github.thibaultbee.srtdroid.core.enums.Transtype
import io.github.thibaultbee.srtdroid.core.models.SrtError
import io.github.thibaultbee.srtdroid.core.models.SrtSocket
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.net.InetSocketAddress
import java.util.concurrent.Executors

/**
 * Device only, and not part of any CI run: the packet sequence path against the libsrt that srtdroid ships, over
 * loopback. Until this has passed on each shipped ABI, that path is proven on a host build of libsrt alone.
 */
@RunWith(AndroidJUnit4::class)
class SrtMessagesInstrumentedTest {
    private fun socket() = SrtSocket().apply {
        setSockFlag(SockOpt.TRANSTYPE, Transtype.LIVE)
        setSockFlag(SockOpt.RCVTIMEO, SrtReader.RCVTIMEO_MS)
    }

    @Test fun sequencesAreConsecutiveAndATimeoutIsATimeout() {
        val worker = Executors.newSingleThreadExecutor()
        val listener = socket()
        val client = socket()
        try {
            listener.bind(InetSocketAddress("::1", 0))
            listener.listen(1)
            val accepted = worker.submit<SrtSocket> { listener.accept().first }
            client.connect(InetSocketAddress("::1", listener.localPort))
            val server = accepted.get()
            val warnings = ArrayList<String>()
            val access = SrtSequenceAccess({ JnaSrt(com.sun.jna.NativeLibrary.getInstance("srtdroid")) }) { warnings += it }
            val messages = access.open(client)
            assertNotNull("sequence access refused: $warnings", messages)
            val link = SequencedLink(messages!!, { SrtError.lastError == ErrorType.ETIMEOUT }, client::close)

            val buf = ByteArray(SrtReader.MESSAGE_MAX)
            val sequences = List(50) { i ->
                server.send(ByteArray(1316) { i.toByte() })
                assertEquals(1316, link.recv(buf))
                assertEquals(i.toByte(), buf[1315])
                messages.sequence
            }
            assertTrue(sequences.all { it >= 0 })
            assertEquals(List(49) { 1 }, sequences.zipWithNext { a, b -> (b - a) and 0x7fffffff })
            assertThrows(SrtTimeout::class.java) { link.recv(buf) }
            server.close()
        } finally {
            client.close()
            listener.close()
            worker.shutdownNow()
        }
    }
}
