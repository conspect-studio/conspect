package studio.conspect.cast.tv

import android.util.Log
import com.sun.jna.Function
import com.sun.jna.Memory
import com.sun.jna.Native
import com.sun.jna.NativeLibrary
import com.sun.jna.Pointer
import io.github.thibaultbee.srtdroid.core.models.SrtSocket
import java.io.IOException

/** The three libsrt functions this needs; a fake implements it in tests. */
internal interface SrtNative {
    fun version(): Int
    fun initControl(control: Pointer)
    fun receive(socket: Int, buf: ByteArray, control: Pointer): Int
}

/** Every symbol is looked up here, before anything is received: a missing one throws [UnsatisfiedLinkError] now. */
internal class JnaSrt(library: NativeLibrary) : SrtNative {
    private val version: Function = library.getFunction("srt_getversion")
    private val init: Function = library.getFunction("srt_msgctrl_init")
    private val recvmsg2: Function = library.getFunction("srt_recvmsg2")

    override fun version(): Int = version.invokeInt(emptyArray())
    override fun initControl(control: Pointer) = init.invokeVoid(arrayOf(control))
    override fun receive(socket: Int, buf: ByteArray, control: Pointer): Int =
        recvmsg2.invokeInt(arrayOf(socket, buf, buf.size, control))
}

/**
 * Receives with the packet sequence number. srtdroid 1.10.1 calls srt_recvmsg2 but does not copy its answer back, so
 * this calls the same function of the same loaded library on srtdroid's socket. In live mode a message is one SRT
 * packet, at most 1456 bytes, so it always fits [SrtReader.MESSAGE_MAX]; srt_recv is srt_recvmsg2 without the answer,
 * with the same result and the same last error.
 */
class SrtMessages internal constructor(
    private val native: SrtNative,
    private val socket: Int,
    private val warn: (String) -> Unit,
) {
    private val control = Memory(GUARDED_SIZE)
    private var failed = false

    /** Of the last message received. */
    var sequence = -1
        private set

    init {
        val version = native.version()
        check(version == LIBSRT_VERSION) { "libsrt ${Integer.toHexString(version)}" }
        // SRT_MSGCTRL as the library itself fills it in: a different layout must never reach srt_recvmsg2.
        control.setMemory(0, GUARDED_SIZE, UNTOUCHED)
        native.initControl(control)
        val size = PKTSEQ + 8 + 2 * Native.POINTER_SIZE
        val fields = (0 until PKTSEQ + 8 step 4).map { control.getInt(it) }
        val groupData = control.getByteArray(PKTSEQ + 8, 2 * Native.POINTER_SIZE)
        val beyond = control.getByteArray(size, (GUARDED_SIZE - size).toInt())
        check(fields == DEFAULTS && groupData.all { it == 0.toByte() } && beyond.all { it == UNTOUCHED }) { "SRT_MSGCTRL layout" }
    }

    /**
     * libsrt's own result: the size, 0 when closed, negative on an error or timeout. A failure of the call itself may
     * come after libsrt handed the message over, so nothing more is received on this connection, in any way. It says
     * nothing about the library, which passed the checks above: the next connection uses sequences again.
     */
    fun receive(buf: ByteArray): Int {
        if (failed) throw IOException("srt read failed")
        val n = try {
            control.setInt(PKTSEQ, -1)
            native.receive(socket, buf, control).also { sequence = control.getInt(PKTSEQ) }
        } catch (e: Exception) {
            fail(e.javaClass.simpleName)
        } catch (e: LinkageError) {
            fail(e.javaClass.simpleName)
        }
        if (n > 0 && sequence < 0) fail("no sequence")
        return n
    }

    private fun fail(why: String): Nothing {
        failed = true
        warn("SRT receive failed, the connection ends: $why")
        throw IOException("srt read failed")
    }

    internal companion object {
        const val LIBSRT_VERSION = 0x010507
        const val SOCKET_FIELD = "srtsocket"
        const val PKTSEQ = 24L // the same in the arm64-v8a, armeabi-v7a and x86_64 libraries
        private const val GUARDED_SIZE = 128L
        private const val UNTOUCHED = 0x55.toByte()
        private val DEFAULTS = listOf(0, -1, 0, 0, 0, 0, -1, -1) // flags, ttl, inorder, boundary, srctime (2), pktseq, msgno
    }
}

/**
 * Decides once per connection whether packet sequences can be had. When they cannot, [open] answers null and the caller
 * receives through srtdroid and judges loss as it did before sequences ([SrtDropGuard]).
 *
 * Only the setup can rule sequences out for good: a missing library or symbol, another version or layout, or a socket
 * handle that is not where it is read. Those are facts about the installed app, so they are said once and not tried
 * again. What happens while receiving belongs to that connection alone.
 */
class SrtSequenceAccess internal constructor(private val load: () -> SrtNative, private val warn: (String) -> Unit) {
    @Volatile
    private var unavailable = false

    fun open(socket: SrtSocket): SrtMessages? = open {
        SrtSocket::class.java.getDeclaredField(SrtMessages.SOCKET_FIELD).apply { isAccessible = true }.getInt(socket)
    }

    internal fun open(handle: () -> Int): SrtMessages? {
        if (unavailable) return null
        return try {
            SrtMessages(load(), handle(), warn)
        } catch (e: Exception) {
            incompatible(e)
        } catch (e: LinkageError) {
            incompatible(e)
        }
    }

    private fun incompatible(e: Throwable): SrtMessages? {
        if (!unavailable) warn("no SRT packet sequences, using the drop counter: ${e.javaClass.simpleName} ${e.message}")
        unavailable = true
        return null
    }

    companion object {
        /** One per process, as the library is. */
        val app = SrtSequenceAccess({ JnaSrt(NativeLibrary.getInstance("srtdroid")) }) { Log.w("SrtDataSource", it) }
    }
}
