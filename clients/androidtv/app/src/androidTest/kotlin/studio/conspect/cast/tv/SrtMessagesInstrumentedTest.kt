package studio.conspect.cast.tv

import android.net.Uri
import androidx.media3.common.C
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DataSpec
import androidx.test.ext.junit.runners.AndroidJUnit4
import io.github.thibaultbee.srtdroid.core.enums.ErrorType
import io.github.thibaultbee.srtdroid.core.enums.SockOpt
import io.github.thibaultbee.srtdroid.core.enums.Transtype
import io.github.thibaultbee.srtdroid.core.models.SrtError
import io.github.thibaultbee.srtdroid.core.models.SrtSocket
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetSocketAddress
import java.net.SocketAddress
import java.nio.ByteBuffer
import java.util.concurrent.Callable
import java.util.concurrent.Executors
import java.util.concurrent.Future
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

/**
 * Device only, and not part of any CI run: the real [SrtDataSource] against the libsrt that srtdroid ships, over
 * loopback. A refused sequence path fails here, it is not skipped. Run it on every shipped ABI (arm64-v8a, armeabi-v7a,
 * x86_64): until then that path is proven on a host build of libsrt alone.
 */
@UnstableApi
@RunWith(AndroidJUnit4::class)
class SrtMessagesInstrumentedTest {
    private val sid = "0123456789abcdefghijkl"
    private val secret = "test-only-passphrase-0123456789"
    private val workers = Executors.newCachedThreadPool()
    private val open = ArrayList<AutoCloseable>()
    private val losses = AtomicInteger()

    @After fun closeEverything() {
        open.asReversed().forEach { runCatching { it.close() } }
        workers.shutdownNow()
    }

    private fun <T> Future<T>.soon(): T = get(20, TimeUnit.SECONDS)

    private fun listener() = SrtSocket().apply {
        setSockFlag(SockOpt.TRANSTYPE, Transtype.LIVE)
        setSockFlag(SockOpt.PBKEYLEN, SrtConfig.PBKEYLEN)
        setSockFlag(SockOpt.PASSPHRASE, secret)
        bind(InetSocketAddress("::1", 0))
        listen(1)
        open += AutoCloseable { close() }
    }

    private class Connected(val source: SrtDataSource, val peer: SrtSocket)

    /** Opens the production source against [listener], through [port] when something stands in between. */
    private fun connect(listener: SrtSocket, port: Int = listener.localPort, access: SrtSequenceAccess = SrtSequenceAccess.app): Connected {
        val events = object : SrtDataSource.Events {
            override fun onConnectFailed() = throw AssertionError("connect failed")
            override fun onLoss() { losses.incrementAndGet() }
        }
        val accepted = workers.submit(Callable { listener.accept().first })
        val source = SrtDataSource(SrtConfig("::1", port, LATENCY_MS, sid, secret), events, access)
        open += AutoCloseable { source.close() }
        assertEquals(C.LENGTH_UNSET.toLong(), source.open(DataSpec(Uri.parse("srt://cast"))))
        return Connected(source, accepted.soon().also { peer -> open += AutoCloseable { peer.close() } })
    }

    /** One picture as one message of seven TS packets; every tenth is an IDR. */
    private fun picture(id: Int): ByteArray = ByteArray(7 * 188) { 0xff.toByte() }.also { m ->
        for (part in 0 until 7) {
            val at = part * 188
            m[at] = 0x47
            m[at + 1] = ((if (part == 0) 0x40 else 0) or 1).toByte() // PID 0x100
            m[at + 2] = 0
            m[at + 3] = (0x10 or ((id * 7 + part) and 15)).toByte()
            if (part == 0) byteArrayOf(0, 0, 1, 0xe0.toByte(), 0, 0, 1, if (id % 10 == 0) 5 else 1).copyInto(m, at + 4)
            m[at + 20] = id.toByte()
        }
    }

    private fun send(peer: SrtSocket, ids: IntRange) = workers.submit {
        for (id in ids) {
            peer.send(picture(id))
            Thread.sleep(5)
        }
    }

    /** The pictures the source hands the player, up to and with [last]; every one must be whole. */
    private fun pictures(source: SrtDataSource, last: Int): List<Int> = workers.submit(Callable {
        val packet = ByteArray(188)
        val ids = ArrayList<Int>()
        do {
            var n = 0
            while (n < 188) n += source.read(packet, n, 188 - n).also { check(it > 0) { "ended" } }
            ids += packet[20].toInt()
        } while (ids.size % 7 != 0 || ids.last() != last)
        ids.chunked(7).map { parts -> parts.distinct().single() }
    }).soon()

    @Test fun theProductionSourceUsesSequencesOnEveryConnection() {
        val listener = listener()
        repeat(2) {
            val c = connect(listener)
            assertTrue("sequence path refused, see the SrtDataSource log", c.source.sequenced)
            send(c.peer, 0..12)
            assertEquals((0..11).toList(), pictures(c.source, last = 11)) // the last one sent stays held
            c.source.close()
            runCatching { c.peer.close() } // libsrt may have ended it already
        }
        assertEquals(0, losses.get())
    }

    /**
     * 16 messages (112 TS packets) never arrive, nor do their retransmissions: the TS counter shows no gap. Picture 4
     * is held when the loss comes and is given up; 10 and 20 are lost, so the next IDR is 30.
     */
    @Test fun aRealGapThatTheCounterHidesRestartsAtTheNextKeyframeOnce() {
        val listener = listener()
        val relay = LossyRelay(listener.localPort, lost = 5..20).also { open += it }
        val c = connect(listener, port = relay.port)
        assertTrue(c.source.sequenced)
        send(c.peer, 0..40)
        assertEquals((0..3) + (30..39), pictures(c.source, last = 39))
        assertEquals(1, losses.get())
        assertEquals("every chosen message was lost at least once", 16, relay.dropped.size)
    }

    /** A silent peer is a timeout that the read survives; closing the source ends the read that is waiting. */
    @Test fun aSilentPeerKeepsTheReadWaitingAndCloseEndsIt() {
        val c = connect(listener())
        assertTrue(c.source.sequenced)
        val read = workers.submit(Callable { c.source.read(ByteArray(188), 0, 188) })
        Thread.sleep(3L * SrtReader.RCVTIMEO_MS)
        assertFalse("ended by a receive timeout", read.isDone)
        c.source.close()
        assertEquals(C.RESULT_END_OF_INPUT, read.soon())
    }

    @Test fun aRefusedSetupStillPlaysThroughSrtdroid() {
        val refused = SrtSequenceAccess({ throw UnsatisfiedLinkError("test") }) { }
        val c = connect(listener(), access = refused)
        assertFalse(c.source.sequenced)
        send(c.peer, 0..12)
        assertEquals((0..11).toList(), pictures(c.source, last = 11))
        assertEquals(0, losses.get())
    }

    @Test fun sequencesAreConsecutiveAndATimeoutIsATimeout() {
        val listener = listener()
        val accepted = workers.submit(Callable { listener.accept().first })
        val client = SrtSocket().apply {
            setSockFlag(SockOpt.TRANSTYPE, Transtype.LIVE)
            setSockFlag(SockOpt.RCVTIMEO, SrtReader.RCVTIMEO_MS)
            setSockFlag(SockOpt.PBKEYLEN, SrtConfig.PBKEYLEN)
            setSockFlag(SockOpt.PASSPHRASE, secret)
            connect(InetSocketAddress("::1", listener.localPort))
            open += AutoCloseable { close() }
        }
        val peer = accepted.soon().also { open += AutoCloseable { it.close() } }
        val messages = SrtSequenceAccess.app.open(client)
        assertNotNull("sequence path refused, see the SrtDataSource log", messages)
        val link = SequencedLink(messages!!, { SrtError.lastError == ErrorType.ETIMEOUT }, client::close)
        val buf = ByteArray(SrtReader.MESSAGE_MAX)
        send(peer, 0 until 50) // a stream: libsrt can hold a lone first message back until more follow
        val sequences = List(50) { i ->
            var n = 0
            while (n == 0) n = try { link.recv(buf) } catch (e: SrtTimeout) { 0 }
            assertEquals(7 * 188, n)
            assertEquals(i.toByte(), buf[20])
            messages.sequence
        }
        assertTrue(sequences.all { it >= 0 })
        assertEquals(List(49) { 1 }, sequences.zipWithNext { a, b -> (b - a) and 0x7fffffff })
        assertThrows(SrtTimeout::class.java) { link.recv(buf) }
    }

    /**
     * Passes UDP between the source and the listener on loopback, but never the data packets [lost] counts from the
     * first one: by sequence number, so retransmissions are lost too. No privilege and no timing is involved.
     */
    private class LossyRelay(listenerPort: Int, private val lost: IntRange) : AutoCloseable {
        private val front = DatagramSocket(InetSocketAddress("::1", 0))
        private val back = DatagramSocket(InetSocketAddress("::1", 0))
        private val listener = InetSocketAddress("::1", listenerPort)
        @Volatile private var source: SocketAddress? = null
        val dropped: MutableSet<Int> = java.util.concurrent.ConcurrentHashMap.newKeySet()
        val port: Int get() = front.localPort

        init {
            pump(front) { p -> source = p.socketAddress; p.socketAddress = listener; back.send(p) }
            var first = -1
            pump(back) { p ->
                val word = ByteBuffer.wrap(p.data, 0, 4).int // the top bit marks a control packet
                if (word >= 0) {
                    if (first < 0) first = word
                    val i = (word - first) and 0x7fffffff
                    if (i in lost) { dropped += i; return@pump }
                }
                p.socketAddress = source ?: return@pump
                front.send(p)
            }
        }

        private fun pump(from: DatagramSocket, pass: (DatagramPacket) -> Unit) = Thread {
            try {
                while (true) pass(DatagramPacket(ByteArray(2048), 2048).also(from::receive))
            } catch (closed: java.io.IOException) {
                // the test is over
            }
        }.apply { isDaemon = true }.start()

        override fun close() { front.close(); back.close() }
    }

    private companion object { const val LATENCY_MS = 120 }
}
