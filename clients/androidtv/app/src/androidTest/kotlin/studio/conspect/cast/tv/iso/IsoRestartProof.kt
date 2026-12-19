package studio.conspect.cast.tv.iso

import android.os.Process
import androidx.test.platform.app.InstrumentationRegistry
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.iso.store.IsoClipStore.Status
import java.io.File
import java.io.IOException
import java.io.RandomAccessFile
import java.security.MessageDigest
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicReference

/** Disposable AVD only. Separate post-release staging and active process-death cases. */
internal class IsoRestartProof(private val revoke: String? = null) {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val context = instrumentation.targetContext
    private val marker = File(context.noBackupFilesDir, "test-restart-proof")
    private val writer = File(context.noBackupFilesDir, "test-active-writer")
    private lateinit var writerId: String

    fun reserveWriter(): File = library { store ->
        check(!writer.exists() && store.list().isEmpty() && store.incompleteIds().isEmpty())
        val reservation = store.reserve(revoke == "mic", 16L * 1024 * 1024)
        writerId = reservation.id
        reservation.file
    }

    fun killWriter(file: File, finished: CountDownLatch, active: () -> Boolean): Nothing {
        check(!finished.await(3, SECONDS) && active())
        val first = file.length()
        check(!finished.await(3, SECONDS) && active())
        val growing = file.length()
        check(first > 0 && growing > first)
        writer.outputStream().use { stream ->
            val out = java.io.DataOutputStream(stream)
            out.writeInt(Process.myPid())
            out.writeUTF(revoke ?: "kill")
            out.writeUTF(writerId)
            out.writeLong(first)
            out.writeLong(growing)
            out.flush()
            stream.fd.sync()
        }
        check(active())
        if (revoke == null) Process.killProcess(Process.myPid()) else {
            val permission = when (revoke) {
                "camera" -> android.Manifest.permission.CAMERA
                "mic" -> android.Manifest.permission.RECORD_AUDIO
                else -> error("unexpected permission")
            }
            instrumentation.uiAutomation.executeShellCommand("pm revoke ${context.packageName} $permission").use {
                finished.await(10, SECONDS)
            }
        }
        error("writer process survived interruption")
    }

    fun verifyWriter(decode: (File) -> String): String = library { store ->
        java.io.DataInputStream(writer.inputStream()).use { input ->
            check(input.readInt() != Process.myPid())
            check(input.readUTF() == (revoke ?: "kill"))
            val id = input.readUTF()
            val first = input.readLong()
            val growing = input.readLong()
            check(first > 0 && growing > first && input.read() == -1)
            val clips = store.list()
            // A surviving media service may still finish the container on binder death.
            val outcome = if (clips.isEmpty()) {
                check(store.incompleteIds() == listOf(id))
                check(runCatching { store.playbackFile(id) }.exceptionOrNull() is IOException)
                "quarantined"
            } else {
                val clip = clips.single()
                check(clip.id == id && clip.status == Status.RECOVERED && clip.microphone == (revoke == "mic"))
                check(store.incompleteIds().isEmpty())
                val file = store.playbackFile(id)
                check(file.length() >= growing)
                decode(file)
                "recovered"
            }
            check(store.timing(id) == null && store.delete(id))
            check(store.list().isEmpty() && store.incompleteIds().isEmpty())
            "$outcome,$first,$growing"
        }.also { check(writer.delete()) }
    }

    fun prepare(source: File) {
        check(!marker.exists() && source.length() > 1)
        library { store ->
            check(store.list().isEmpty() && store.incompleteIds().isEmpty())
            fun stage(truncate: Boolean = false): String {
                val reservation = store.reserve(false, source.length())
                source.inputStream().use { input ->
                    reservation.file.outputStream().use { check(input.copyTo(it) == source.length()) }
                }
                if (truncate) RandomAccessFile(reservation.file, "rw").use { it.setLength(source.length() - 1) }
                return reservation.id
            }
            val prior = stage()
            check(store.publish(prior)?.status == Status.COMPLETE)
            val pending = stage()
            val tail = stage(truncate = true)
            check(store.list().single().id == prior && store.incompleteIds().isEmpty())
            java.io.DataOutputStream(marker.outputStream()).use {
                it.writeInt(Process.myPid())
                it.writeUTF(prior)
                it.writeUTF(pending)
                it.writeUTF(tail)
                it.write(digest(source))
            }
        }
    }

    fun verify(decode: (File) -> String): String = library { store ->
        // No manual recover(): exercise the controller's first disk task in a new process.
        java.io.DataInputStream(marker.inputStream()).use { input ->
            check(input.readInt() != Process.myPid())
            val prior = input.readUTF()
            val pending = input.readUTF()
            val tail = input.readUTF()
            val original = ByteArray(32).also { input.readFully(it) }
            val clips = store.list().associateBy { it.id }
            check(clips.keys == setOf(prior, pending) && clips.values.all { it.microphone == false })
            check(clips.getValue(prior).status == Status.COMPLETE && clips.getValue(pending).status == Status.RECOVERED)
            check(store.timing(pending) == null && store.incompleteIds() == listOf(tail))
            check(runCatching { store.playbackFile(tail) }.exceptionOrNull() is IOException)
            for (id in listOf(prior, pending)) check(original.contentEquals(digest(store.playbackFile(id))))
            val result = decode(store.playbackFile(pending))
            for (id in listOf(tail, pending, prior)) check(store.delete(id))
            check(store.list().isEmpty() && store.incompleteIds().isEmpty())
            result
        }.also { check(marker.delete()) }
    }

    private fun digest(file: File): ByteArray {
        val hash = MessageDigest.getInstance("SHA-256")
        file.inputStream().use { stream ->
            val buffer = ByteArray(65536)
            while (true) {
                val n = stream.read(buffer)
                if (n < 0) break
                hash.update(buffer, 0, n)
            }
        }
        return hash.digest()
    }

    private fun <T> library(work: (IsoClipStore) -> T): T {
        val done = CountDownLatch(1)
        val result = AtomicReference<Result<T>>()
        instrumentation.runOnMainSync {
            IsoController.get(context).library(work) { result.set(it); done.countDown() }
        }
        check(done.await(60, SECONDS))
        return result.get().getOrThrow()
    }
}
