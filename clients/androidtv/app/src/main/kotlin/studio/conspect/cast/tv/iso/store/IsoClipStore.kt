package studio.conspect.cast.tv.iso.store

import java.io.Closeable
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
    private val syncMedia: (File) -> Unit = { file -> file.inputStream().use { it.fd.sync() } },
    private val validator: (File, Boolean) -> Boolean,
) {
    constructor(noBackupFilesDir: File, validator: (File, Boolean) -> Boolean) :
        this(noBackupFilesDir, usableBytes = { it.usableSpace }, validator = validator)

    data class Reservation(val id: String, val file: File, val microphone: Boolean)

    /** One take opened on the store's worker. It can then be copied on another thread without the store. */
    class ExportSource internal constructor(val file: File, val bytes: Long) : Closeable {
        private val input = file.inputStream()

        /** Once only. The destination opens last: the provider may truncate it on open. */
        fun copyTo(destination: () -> OutputStream): Long = destination().use { out ->
            input.copyTo(out).also { if (it != bytes) throw IOException("Incomplete ISO copy") }
        }

        override fun close() = input.close()
    }

    // Commit status with the bytes, never as a second write after publication. Old clips had
    // no completion marker, so an upgrade must not infer a clean stop from their existence.
    enum class Status(internal val filename: String) {
        COMPLETE("complete.mp4"), INTERRUPTED("interrupted.mp4"), LOW_SPACE("low-space.mp4"),
        RECOVERED("recovered.mp4"), UNKNOWN("clip.mp4")
    }
    data class Clip(val id: String, val bytes: Long, val modifiedAtMillis: Long,
        val status: Status = Status.UNKNOWN, val microphone: Boolean? = null)

    private val root = File(noBackupFilesDir.canonicalFile, "iso-clips")

    init {
        require(reserveBytes >= 0)
        if ((!root.mkdir() && !root.isDirectory) || root.canonicalFile != root) {
            throw IOException("Private ISO storage unavailable")
        }
    }

    /** Capacity estimate, not a filesystem quota. The recorder must also handle space loss. */
    fun reserve(microphone: Boolean, expectedBytes: Long): Reservation {
        val dir = claim(expectedBytes, 1)
        // Encode the opt-in in the pending name so a crash cannot separate it from the bytes.
        val file = File(dir, if (microphone) MIC else SILENT)
        if (!file.createNewFile()) throw IOException("Cannot create ISO output")
        return Reservation(dir.name, file, microphone)
    }

    private fun claim(expectedBytes: Long, copies: Int): File {
        require(expectedBytes > 0)
        val free = usableBytes(root)
        if (free < reserveBytes || (free - reserveBytes) / copies < expectedBytes) {
            throw IOException("Insufficient space for ISO recording")
        }
        // Exclusive directory creation claims every state of the ID, including the final name.
        val dir = directory(UUID.randomUUID().toString())
        if (!dir.mkdir()) throw IOException("Cannot reserve ISO take")
        return dir
    }

    internal data class SharedTake(val id: String, val video: File, val audio: File)

    /** Before handoff only. Never infer a silent clip from a failed mic recording. */
    internal fun abandonShared(take: SharedTake, discard: Boolean) {
        val dir = directory(take.id)
        require(take.video == File(dir, VIDEO) && take.audio == File(dir, AUDIO))
        check(File(dir, SHARED).regular() && dir.publishedNames().isEmpty() &&
            listOf(MIC, SILENT, INCOMPLETE).none { File(dir, it).exists() })
        if (discard) {
            dir.clearStaging()
            dir.delete()
        } else check(File(dir, INCOMPLETE).createNewFile())
    }

    /** Explicit mic opt-in only. Budget for combined inputs and a second copy during mux. */
    internal fun reserveShared(expectedBytes: Long): SharedTake {
        val dir = claim(expectedBytes, 2)
        for (name in listOf(SHARED, VIDEO, AUDIO)) {
            if (!File(dir, name).createNewFile()) throw IOException("Cannot stage ISO inputs")
        }
        return SharedTake(dir.name, File(dir, VIDEO), File(dir, AUDIO))
    }

    /** Recheck as the take grows. Compare by subtraction so even impossible estimates fail closed. */
    internal fun hasMuxRoom(take: SharedTake, headroom: Long): Boolean {
        require(headroom > 0)
        val dir = directory(take.id)
        require(take.video == File(dir, VIDEO) && take.audio == File(dir, AUDIO))
        if (!File(dir, SHARED).regular() || !take.video.regular() || !take.audio.regular()) return false
        var remaining = usableBytes(root)
        for (bytes in listOf(reserveBytes, headroom, take.video.length(), take.audio.length())) {
            if (remaining < bytes) return false
            remaining -= bytes
        }
        return true
    }

    /** After both writers release. Only a successful, closed mux can enter normal mic recovery. */
    internal fun joinShared(take: SharedTake, headroom: Long, mux: (File, File, File) -> Unit) {
        val dir = directory(take.id)
        val candidate = File(dir, JOIN)
        val pending = File(dir, MIC)
        if (!hasMuxRoom(take, headroom) || dir.publishedNames().isNotEmpty() ||
            listOf(MIC, SILENT, INCOMPLETE).any { File(dir, it).exists() } || !candidate.createNewFile()) {
            throw IOException("Cannot start ISO mux")
        }
        mux(take.video, take.audio, candidate)
        if (!candidate.regular() || candidate.length() == 0L || !candidate.renameTo(pending)) {
            throw IOException("Cannot hand off ISO mux")
        }
    }

    private fun File.clearStaging() {
        if (!File(this, SHARED).regular()) return
        for (name in listOf(VIDEO, AUDIO, JOIN, SHARED)) {
            val file = File(this, name)
            if (file.exists() && (!file.regular() || !file.delete())) throw IOException("Cannot clear ISO staging")
        }
    }

    /** Call only after recorder release. Same-directory rename commits the entire take at once. */
    fun publish(id: String, status: Status = Status.COMPLETE): Clip? {
        val dir = directory(id)
        val incomplete = File(dir, INCOMPLETE)
        if (dir.publishedNames().isNotEmpty() || incomplete.exists()) return null
        val mic = File(dir, MIC)
        val silent = File(dir, SILENT)
        if (File(dir, SHARED).regular() && silent.exists()) return null
        val source = when {
            mic.regular() && !silent.exists() -> mic
            silent.regular() && !mic.exists() -> silent
            else -> return null
        }
        // A fragmented take that ended on a fault (encoder error, disk full) keeps every whole fragment.
        if (status != Status.COMPLETE && source.length() > 0) runCatching { IsoFragments.truncateToFragments(source) }
        val valid = source.length() > 0 && validator(source, source == mic)
        // Flush valid media on the I/O worker before making it playable or reclaiming inputs.
        // A reported sync error leaves the pending name for recovery, not an invalid clip.
        // This is a file barrier, not a guarantee that the directory rename survives power loss.
        if (valid) syncMedia(source)
        val final = File(dir, publishedName(status, source == mic))
        val target = if (valid) final else incomplete
        if (target.exists() || !source.renameTo(target)) throw IOException("Cannot finalize ISO take")
        if (valid) try { dir.clearStaging() } catch (_: IOException) { /* retry after restart */ }
        return if (valid) final.clip() else null
    }

    /** Root enumeration must succeed. A single failed read or rename leaves that pending
     * take for the next startup without blocking access to unrelated recordings. */
    fun recover(): List<Clip> = directories().mapNotNull { dir ->
        try {
            val marker = File(dir, SHARED)
            if (marker.regular() && !File(dir, MIC).exists() && !File(dir, SILENT).exists()) {
                // Never infer successful finalization from a playable partial mux or silent input.
                if (dir.published()?.clip()?.microphone == true) dir.clearStaging()
                else if (dir.publishedNames().isEmpty()) File(dir, INCOMPLETE).createNewFile()
                null
            } else {
                // A fragmented live take ended abruptly (kill, crash, flat battery): cut the torn tail back to its last
                // whole fragment, then publish as RECOVERED. A plain MP4 is left as it is.
                for (name in listOf(MIC, SILENT)) {
                    val f = File(dir, name)
                    if (f.regular()) runCatching { IsoFragments.truncateToFragments(f) }
                }
                publish(dir.name, Status.RECOVERED)
            }
        } catch (_: IOException) {
            null
        }
    }

    fun list(): List<Clip> = directories().mapNotNull { dir ->
        dir.published()?.clip()
    }.sortedByDescending { it.modifiedAtMillis }

    fun incompleteIds(): List<String> = directories().filter { File(it, INCOMPLETE).regular() }.map { it.name }

    /** Private, read-only by contract. Do not share the path with another app. */
    fun playbackFile(id: String): File = directory(id).published()
        ?: throw IOException("ISO clip unavailable")

    internal fun saveTiming(clip: Clip, timing: IsoTiming) {
        val dir = directory(clip.id)
        check(dir.published()?.clip() == clip)
        TimingRecord.write(dir, clip, timing)
    }

    internal fun timing(id: String): IsoTiming? {
        val dir = directory(id)
        val clip = dir.published()?.clip() ?: return null
        return try { TimingRecord.read(dir, clip) } catch (_: Exception) { null }
    }

    /** The caller supplies and closes the explicitly selected destination. */
    fun export(id: String, destination: OutputStream): Long =
        playbackFile(id).inputStream().use { it.copyTo(destination) }

    /**
     * The bytes of a take that failed our own check ("needs repair"), never lost (lead, run 51873903508): its size,
     * or null when there is none. Kept under its quarantine name; never offered for playback in the app.
     */
    fun needsRepairBytes(id: String): Long? = File(directory(id), INCOMPLETE).takeIf { it.regular() }?.length()

    /** Recheck the immutable snapshot, then open exactly that published take. */
    internal fun openPublished(expected: Clip): ExportSource {
        check(expected.bytes > 0 && list().singleOrNull { it.id == expected.id } == expected)
        return ExportSource(playbackFile(expected.id), expected.bytes)
    }

    /** The quarantined bytes as recorded. Fails for an absent or empty file. */
    fun openNeedsRepair(id: String): ExportSource {
        val file = File(directory(id), INCOMPLETE).takeIf { it.regular() && it.length() > 0 } ?: throw IOException("No raw take")
        return ExportSource(file, file.length())
    }

    fun exportNeedsRepair(id: String, destination: () -> OutputStream): Long =
        openNeedsRepair(id).use { it.copyTo(destination) }

    /** Never delete a pending recorder output. */
    fun delete(id: String): Boolean {
        val dir = directory(id)
        val file = dir.published() ?: File(dir, INCOMPLETE).takeIf { it.regular() }
            ?: return false
        // Removing the terminal name would let startup recovery publish stale bytes under
        // this same ID, possibly with a different microphone choice. Preserve both on conflict.
        val names = dir.list() ?: throw IOException("Cannot inspect ISO directory")
        if (MIC in names || SILENT in names) throw IOException("Conflicting pending ISO take")
        // The library confirms by ID, not filename. Never guess which terminal entry was selected.
        if (INCOMPLETE in names && names.any { it in PROFILES }) throw IOException("Conflicting ISO entries")
        dir.clearStaging()
        for (name in listOf(TimingRecord.NAME, TimingRecord.TEMP)) {
            val record = File(dir, name)
            if (record.exists() && (!record.regular() || !record.delete())) throw IOException("Cannot delete timing record")
        }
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
    private fun File.publishedNames(): List<String> {
        if (!exists()) return emptyList()
        return (list() ?: throw IOException("Cannot inspect ISO directory")).filter { it in PROFILES }
    }
    private fun File.published() = publishedNames().singleOrNull()?.let { File(this, it) }?.takeIf { it.regular() }
    private fun File.clip(): Clip {
        val (status, mic) = PROFILES.getValue(name)
        return Clip(parentFile!!.name, length(), lastModified(), status, mic)
    }

    private companion object {
        fun publishedName(status: Status, mic: Boolean) = (if (mic) "mic-" else "silent-") + status.filename
        val PROFILES = buildMap<String, Pair<Status, Boolean?>> {
            for (status in Status.values()) {
                put(status.filename, status to null) // Already published without an audio marker.
                for (mic in listOf(false, true)) put(publishedName(status, mic), status to mic)
            }
        }
        val ID = Regex("[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
        const val MIC = "pending-mic.mp4"
        const val SILENT = "pending-silent.mp4"
        const val INCOMPLETE = "incomplete.mp4"
        const val SHARED = "shared-mic.stage"
        const val VIDEO = "shared-camera.mp4"
        const val AUDIO = "shared-audio.m4a"
        const val JOIN = "shared-joining.mp4"
    }
}
