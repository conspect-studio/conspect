package studio.conspect.cast.tv.iso

import android.os.SystemClock
import studio.conspect.cast.tv.iso.camera.IsoReason
import studio.conspect.cast.tv.iso.camera.LocalMicSource
import java.io.File
import kotlin.concurrent.thread

/** Off-main AAC owner for a single shared take. Never consumes or stops the live branch.
 * Caller owns capture shutdown and must separately confirm sensor release. Completion
 * runs on the writer thread after closing the codec, not on the capture or UI thread. */
internal class SharedWriter private constructor(private val source: LocalMicSource) {
    data class Result(val complete: Boolean, val samples: Long, val packets: Int,
        val maxErrorUs: Long, val gapsUs: Long)

    @Volatile var samples = 0L
        private set
    @Volatile var packets = 0
        private set
    @Volatile private var boundary: Long? = null
    private var aborted = false

    /** Nonblocking local clean stop. If capture never started there is nothing to finalize. */
    fun stop(): Long? {
        val end = source.sealIso()
        if (end == null) source.stopIso() else boundary = end
        return end
    }

    @Synchronized fun abort() {
        aborted = true
        source.stopIso()
    }

    private fun write(file: File): Result {
        var error = 0L
        var gaps = 0L
        val success = runCatching {
            SharedAac.open(file).use { encoder ->
                try {
                    while (true) {
                        val end = boundary
                        if (end != null && samples == end) break
                        if (!encoder.feed(source)) SystemClock.sleep(3)
                        samples = encoder.count
                        packets = encoder.packets
                    }
                    check(source.isoAllowed())
                    encoder.finish()
                    check(source.isoAllowed())
                } finally {
                    packets = encoder.packets
                    error = encoder.maxErrorUs
                    gaps = encoder.gapsUs
                }
            }
        }.isSuccess
        return synchronized(this) {
            source.stopIso()
            Result(success && !aborted && source.isoReason == IsoReason.STOPPED, samples, packets, error, gaps)
        }
    }

    companion object {
        fun start(source: LocalMicSource, file: File, finished: (Result) -> Unit): SharedWriter {
            val writer = SharedWriter(source)
            try {
                thread(name = "iso-aac") { finished(writer.write(file)) }
            } catch (failure: Throwable) {
                writer.abort()
                throw failure
            }
            return writer
        }
    }
}
