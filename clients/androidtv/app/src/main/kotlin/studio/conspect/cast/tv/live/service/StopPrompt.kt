package studio.conspect.cast.tv.live.service

import android.util.AtomicFile
import java.io.File
import java.util.UUID

/** An authorization for one notification prompt, not a command to stop any live session. */
internal data class StopPrompt(val startedAtMs: Long, val token: String, val issuedMs: Long) {
    fun accepts(startedAtMs: Long, token: String?, nowMs: Long) =
        this.startedAtMs == startedAtMs && this.token == token && nowMs - issuedMs in 0 until WINDOW_MS

    companion object {
        const val WINDOW_MS = 5_000L
        fun create(startedAtMs: Long, nowMs: Long) = StopPrompt(startedAtMs, UUID.randomUUID().toString(), nowMs)
    }
}

/** Only the live service writes this; the watchdog never edits notification confirmations. */
internal class StopPromptStore(file: File) {
    private val file = AtomicFile(file)

    fun save(prompt: StopPrompt) {
        val out = file.startWrite()
        try {
            out.write("${prompt.startedAtMs}\n${prompt.token}\n${prompt.issuedMs}".toByteArray())
            file.finishWrite(out)
        } catch (e: Exception) {
            file.failWrite(out)
            throw e
        }
    }

    fun load(): StopPrompt? {
        if (!file.baseFile.exists()) return null
        val parts = file.readFully().decodeToString().split('\n')
        if (parts.size != 3 || parts[1].isBlank()) return null
        return StopPrompt(parts[0].toLongOrNull() ?: return null, parts[1], parts[2].toLongOrNull() ?: return null)
    }

    fun clear() = file.delete()
}
