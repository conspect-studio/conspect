package studio.conspect.cast.tv

import com.sun.jna.Library
import com.sun.jna.Native
import com.sun.jna.NativeLong
import com.sun.jna.Pointer
import com.sun.jna.Structure
import io.github.thibaultbee.srtdroid.core.models.SrtSocket

/** libsrt's SRT_MSGCTRL (1.5.7). */
@Structure.FieldOrder("flags", "msgttl", "inorder", "boundary", "srctime", "pktseq", "msgno", "grpdata", "grpdataSize")
class SrtMsgCtrl : Structure() {
    @JvmField var flags = 0
    @JvmField var msgttl = -1
    @JvmField var inorder = 0
    @JvmField var boundary = 0
    @JvmField var srctime = 0L
    @JvmField var pktseq = -1
    @JvmField var msgno = -1
    @JvmField var grpdata: Pointer? = null
    @JvmField var grpdataSize = NativeLong(0)
}

/**
 * Receives with the packet sequence number. srtdroid 1.10.1 calls srt_recvmsg2 but does not copy its answer back, so
 * this calls the same function of the same loaded library on srtdroid's socket.
 */
class SrtMessages internal constructor(private val api: Api, private val socket: Int) {
    interface Api : Library {
        @Suppress("FunctionName")
        fun srt_recvmsg2(u: Int, buf: ByteArray, len: Int, mctrl: SrtMsgCtrl): Int
    }

    private val ctrl = SrtMsgCtrl()

    /** Of the last message received. */
    val sequence: Int get() = ctrl.pktseq

    /** libsrt's own result: the size, 0 when closed, negative on an error or timeout. */
    fun recv(buf: ByteArray): Int {
        ctrl.pktseq = SrtLossGuard.UNKNOWN
        return api.srt_recvmsg2(socket, buf, buf.size, ctrl)
    }

    companion object {
        const val SOCKET_FIELD = "srtsocket"

        internal fun api(library: String): Api = Native.load(library, Api::class.java)

        /** Null when the library or the socket handle cannot be reached: the caller then receives without sequences. */
        fun of(s: SrtSocket): SrtMessages? = try {
            val handle = SrtSocket::class.java.getDeclaredField(SOCKET_FIELD).apply { isAccessible = true }.getInt(s)
            SrtMessages(api("srtdroid"), handle)
        } catch (e: ReflectiveOperationException) {
            null
        } catch (e: LinkageError) {
            null
        }
    }
}
