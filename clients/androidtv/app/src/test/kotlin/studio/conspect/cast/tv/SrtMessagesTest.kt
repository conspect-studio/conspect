package studio.conspect.cast.tv

import com.sun.jna.Native
import com.sun.jna.NativeLibrary
import com.sun.jna.Pointer
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.IOException

/** Real JNA memory and symbol lookup on the JVM, a fake libsrt. The Android library is not loaded here. */
class SrtMessagesTest {
    private val warnings = ArrayList<String>()

    private open class Fake(private val version: Int = SrtMessages.LIBSRT_VERSION) : SrtNative {
        var calls = 0
        var answer: (ByteArray, Pointer) -> Int = { _, _ -> throw AssertionError("received") }
        override fun version() = version
        override fun initControl(control: Pointer) {
            listOf(0, -1, 0, 0, 0, 0, -1, -1).forEachIndexed { i, v -> control.setInt(i * 4L, v) }
            control.setMemory(32, 2L * Native.POINTER_SIZE, 0)
        }
        override fun receive(socket: Int, buf: ByteArray, control: Pointer): Int {
            assertEquals(7, socket)
            calls += 1
            return answer(buf, control)
        }
    }

    private fun access(load: () -> SrtNative) = SrtSequenceAccess(load) { warnings += it }

    private fun refused(load: () -> SrtNative) {
        warnings.clear()
        var loads = 0
        val access = access { loads += 1; load() }
        assertNull(access.open { 7 })
        assertNull(access.open { 7 })
        assertEquals("not tried again", 1, loads)
        assertEquals("said once", 1, warnings.size)
    }

    /** A library without the symbols, looked up for real: it must be refused here and not at the first receive. */
    @Test fun aMissingSymbolIsFoundBeforeAnythingIsReceived() {
        refused { JnaSrt(NativeLibrary.getProcess()) }
        assertTrue(warnings.single(), "UnsatisfiedLinkError" in warnings.single())
    }

    @Test fun aMissingLibraryAnotherVersionOrAnotherLayoutIsRefused() {
        refused { throw UnsatisfiedLinkError("no library") }
        refused { Fake(version = 0x010508) }
        refused { object : Fake() { override fun initControl(control: Pointer) { super.initControl(control); control.setInt(24, 0) } } }
        refused { object : Fake() { override fun initControl(control: Pointer) { super.initControl(control); control.setInt(32L + 2 * Native.POINTER_SIZE, 0) } } }
        refused { object : Fake() { override fun initControl(control: Pointer) = Unit } }
    }

    @Test fun anUnreachableSocketHandleIsRefused() {
        for (e in listOf(NoSuchFieldException("srtsocket"), SecurityException(), IllegalArgumentException())) {
            warnings.clear()
            assertNull(access { Fake() }.open { throw e })
            assertEquals(1, warnings.size)
        }
    }

    private fun link(fake: Fake, access: SrtSequenceAccess = access { fake }, timedOut: Boolean = false): Pair<SequencedLink, SrtMessages> {
        val messages = checkNotNull(access.open { 7 })
        return SequencedLink(messages, { timedOut }, {}) to messages
    }

    @Test fun sizeSequenceTimeoutAndCloseAreReported() {
        val fake = Fake()
        val (link, messages) = link(fake)
        fake.answer = { buf, c -> buf[0] = 9; c.setInt(SrtMessages.PKTSEQ, 41); 1316 }
        val buf = ByteArray(1500)
        assertEquals(1316, link.recv(buf))
        assertEquals(41, messages.sequence)
        assertEquals(9, buf[0].toInt())
        fake.answer = { _, _ -> 0 }
        assertEquals("srt closed", assertThrows(IOException::class.java) { link.recv(buf) }.message)
        fake.answer = { _, _ -> -1 }
        assertThrows(IOException::class.java) { link.recv(buf) }
        assertThrows(SrtTimeout::class.java) { link(fake, timedOut = true).first.recv(buf) }
        assertEquals(emptyList<String>(), warnings) // none of these is a failure of the access
    }

    /**
     * libsrt may have handed the message over already, so nothing more is received on this connection. The library is
     * fine: later connections must not lose sequences for the life of the process.
     */
    @Test fun aFailedReceiveEndsOnlyItsOwnConnection() {
        val failures = listOf<(ByteArray, Pointer) -> Int>(
            { _, _ -> throw IllegalStateException() }, { _, _ -> throw UnsatisfiedLinkError() }, { _, _ -> 1316 }, // no sequence
        )
        for (failure in failures) {
            warnings.clear()
            val fake = Fake().apply { answer = failure }
            var loads = 0
            val access = access { loads += 1; fake }
            val (link, _) = link(fake, access)
            val reader = SrtReader(link)
            repeat(2) { assertThrows(IOException::class.java) { reader.read(ByteArray(10), 0, 10) } }
            assertEquals("never received again on this connection", 1, fake.calls)
            assertEquals(1, warnings.size)

            fake.answer = { _, c -> c.setInt(SrtMessages.PKTSEQ, 5); 188 }
            val (next, messages) = link(fake, access)
            assertEquals(188, next.recv(ByteArray(1500)))
            assertEquals(5, messages.sequence)
            assertEquals(2, loads)
            assertEquals("the setup was never called incompatible", 1, warnings.size)
        }
    }

    /** A failure of one connection must not hide that another one is refused for good, or the other way round. */
    @Test fun anIncompatibleSetupStaysRefusedAfterAReceiveFailure() {
        var fake = Fake().apply { answer = { _, _ -> throw IllegalStateException() } }
        val access = access { fake }
        assertThrows(IOException::class.java) { link(fake, access).first.recv(ByteArray(1500)) }
        fake = Fake(version = 0x010508)
        assertNull(access.open { 7 })
        fake = Fake()
        assertNull(access.open { 7 })
        assertEquals(2, warnings.size)
    }

    @Test fun aClosedLinkNeverUsesTheHandleAgain() {
        val fake = Fake()
        var closes = 0
        val link = SequencedLink(checkNotNull(access { fake }.open { 7 }), { false }, { closes += 1 })
        link.close()
        assertEquals("srt closed", assertThrows(IOException::class.java) { link.recv(ByteArray(1500)) }.message)
        assertEquals(0, fake.calls)
        assertEquals(1, closes)
        assertEquals(emptyList<String>(), warnings)
    }

    @Test fun aWholeLiveMessageFitsTheReadersBuffer() = assertTrue(SrtReader.MESSAGE_MAX >= 1456)
}

/** The fallback judges loss as the app did before packet sequences. */
class SrtDropGuardTest {
    private val stream = TsMessages()
    private var now = 1_000L
    private var drops = 0
    private var reads = 0
    private var losses = 0
    private val guard = SrtDropGuard({ reads += 1; drops }, { losses += 1 }, { now }, TsIdrFilter { now })

    private fun feed(range: IntRange): Map<Int, List<Int>> {
        val out = java.io.ByteArrayOutputStream()
        for (i in range) out.write(guard.process(stream.messages[i], stream.messages[i].size))
        return stream.released(out.toByteArray())
    }

    @Test fun aGapIsALossAndADropSoonAfterIsTheSameOne() {
        feed(0..3)
        feed(5..8)
        assertEquals(1, losses)
        drops = 1
        now += 300
        feed(9..9)
        assertEquals(1, losses)
    }

    @Test fun aRiseWithoutAGapIsALossAtTheNextLook() {
        feed(0..3)
        assertEquals(1, reads)
        drops = 16
        now += 249
        feed(4..4)
        assertEquals("looked at most every 250 ms", 1, reads)
        now += 1
        feed(5..5)
        assertEquals(2, reads)
        assertEquals(1, losses)
        assertEquals("the next picture is the next IDR", 10, feed(6..60).keys.first())
    }

    @Test fun aFailedLookIsIgnored() {
        val failing = SrtDropGuard({ throw IllegalStateException() }, { losses += 1 }, { now })
        for (m in stream.messages) failing.process(m, m.size)
        assertEquals(0, losses)
    }
}
