package studio.conspect.cast.tv.iso.store

import java.io.File
import java.io.IOException
import java.io.OutputStream
import java.util.UUID

/**
 * Single-writer library under Context.noBackupFilesDir. Serialize calls on an I/O worker;
 * recover once at process startup, never while a recorder has an open output.
 * The validator must reject malformed media and tracks inconsistent with the original opt-in.
 * Return false for invalid media; throw on transient failure to leave the take for retry.
 */
class IsoClipStore(
    noBackupFilesDir: File,
    private val reserveBytes: Long = 64L * 1024 * 1024,
    private val usableBytes: (File) -> Long = { it.usableSpace },
    private val validator: (File, Boolean) -> Boolean,
) {
    constructor(noBackupFilesDir: File, validator: (File, Boolean) -> Boolean) :
        this(noBackupFilesDir, usableBytes = { it.usableSpace }, validator = validator)

    data class Reservation(val id: String, val file: File, val microphone: Boolean)
    // Commit status with the bytes, never as a second write after publication. Old clips had
    // no completion marker, so an upgrade must not infer a clean stop from their existence.
    enum class Status(internal val filename: String) {
        COMPLETE("complete.mp4"), INTERRUPTED("interrupted.mp4"), LOW_SPACE("low-space.mp4"),
        RECOVERED("recovered.mp4"), UNKNOWN("clip.mp4")
    }
    data class Clip(val id: String, val bytes: Long, val modifiedAtMillis: Long, val status: Status = Status.UNKNOWN)

    private val root = File(noBackupFilesDir.canonicalFile, "iso-clips")

    init {
        require(reserveBytes >= 0)
        if ((!root.mkdir() && !root.isDirectory) || root.canonicalFile != root) {
            throw IOException("Private ISO storage unavailable")
        }
    }

    /** Capacity estimate, not a filesystem quota. The recorder must also handle space loss. */
    fun reserve(microphone: Boolean, expectedBytes: Long): Reservation {
        require(expectedBytes > 0)
        val free = usableBytes(root)
        if (free < reserveBytes || free - reserveBytes < expectedBytes) {
            throw IOException("Insufficient space for ISO recording")
        }
        // Exclusive directory creation claims every state of the ID, including the final name.
        val dir = directory(UUID.randomUUID().toString())
        if (!dir.mkdir()) throw IOException("Cannot reserve ISO take")
        // Encode the opt-in in the pending name so a crash cannot separate it from the bytes.
        val file = File(dir, if (microphone) MIC else SILENT)
        if (!file.createNewFile()) throw IOException("Cannot create ISO output")
        return Reservation(dir.name, file, microphone)
    }

    /** Call only after recorder release. Same-directory rename commits the entire take at once. */
    fun publish(id: String, status: Status = Status.COMPLETE): Clip? {
        val dir = directory(id)
        val final = File(dir, status.filename)
        val incomplete = File(dir, INCOMPLETE)
        if (Status.values().any { File(dir, it.filename).exists() } || incomplete.exists()) return null
        val mic = File(dir, MIC)
        val silent = File(dir, SILENT)
        val source = when {
            mic.regular() && !silent.exists() -> mic
            silent.regular() && !mic.exists() -> silent
            else -> return null
        }
        val valid = source.length() > 0 && validator(source, source == mic)
        val target = if (valid) final else incomplete
        if (target.exists() || !source.renameTo(target)) throw IOException("Cannot finalize ISO take")
        return if (valid) final.clip() else null
    }

    /** Only newly recovered clips. Already published and quarantined takes stay untouched. */
    fun recover(): List<Clip> = directories().mapNotNull { publish(it.name, Status.RECOVERED) }

    fun list(): List<Clip> = directories().mapNotNull { dir ->
        dir.published()?.clip()
    }.sortedByDescending { it.modifiedAtMillis }

    fun incompleteIds(): List<String> = directories().filter { File(it, INCOMPLETE).regular() }.map { it.name }

    /** Private, read-only by contract. Do not share the path with another app. */
    fun playbackFile(id: String): File = directory(id).published()
        ?: throw IOException("ISO clip unavailable")

    /** The caller supplies and closes the explicitly selected destination. */
    fun export(id: String, destination: OutputStream): Long =
        playbackFile(id).inputStream().use { it.copyTo(destination) }

    /** Never delete a pending recorder output. */
    fun delete(id: String): Boolean {
        val dir = directory(id)
        val file = dir.published() ?: File(dir, INCOMPLETE).takeIf { it.regular() }
            ?: return false
        if (!file.delete()) throw IOException("Cannot delete ISO take")
        dir.delete() // Best effort; never recursively delete unexpected entries.
        return true
    }

    private fun directory(id: String): File {
        require(ID.matches(id)) { "Invalid ISO clip ID" }
        return File(root, id).also {
            if (it.canonicalFile != it) throw IOException("Invalid ISO directory")
        }
    }

    private fun directories(): List<File> {
        val entries = root.listFiles() ?: throw IOException("Cannot list ISO takes")
        return entries.filter { ID.matches(it.name) && it.isDirectory && it.canonicalFile == it }
    }

    private fun File.regular() = isFile && canonicalFile == this
    private fun File.published() = Status.values().map { File(this, it.filename) }.singleOrNull { it.regular() }
    private fun File.clip() = Clip(parentFile!!.name, length(), lastModified(), Status.values().single { it.filename == name })

    private companion object {
        val ID = Regex("[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
        const val MIC = "pending-mic.mp4"
        const val SILENT = "pending-silent.mp4"
        const val INCOMPLETE = "incomplete.mp4"
    }
}
