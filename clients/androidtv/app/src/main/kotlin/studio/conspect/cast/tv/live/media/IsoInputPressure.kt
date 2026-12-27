package studio.conspect.cast.tv.live.media

import java.util.concurrent.locks.ReentrantLock

/** Sparse, in-memory samples. Flush only after all input users drain; process death loses them. */
internal class IsoInputPressure(private val slowUs: Long) {
    private class Note {
        var ptsUs = 0L
        var priorQueuedUs = -1L
        var elapsedUs = 0L
    }
    private val lock = ReentrantLock()
    private val refused = Array(16) { Note() }
    private val delayed = Array(24) { Note() }
    private var refusals = 0
    private var delays = 0
    private var prior = -1L
    private var flushed = false

    fun record(ptsUs: Long, elapsedUs: Long, queued: Boolean) {
        if (!lock.tryLock()) return
        try {
            val previous = prior
            if (queued && ptsUs > prior) prior = ptsUs
            val note = if (!queued) {
                if (refusals == refused.size) return
                refused[refusals++]
            } else {
                if (delays == delayed.size || (elapsedUs <= slowUs && (previous < 0 || ptsUs - previous <= slowUs))) return
                delayed[delays++]
            }
            note.ptsUs = ptsUs
            note.priorQueuedUs = previous
            note.elapsedUs = elapsedUs
        } finally { lock.unlock() }
    }

    fun flush(log: (String) -> Unit) {
        if (flushed) return
        flushed = true
        fun emit(kind: String, note: Note) {
            runCatching { log("iso_input kind=$kind pts_us=${note.ptsUs} prior_queued_pts_us=${note.priorQueuedUs} elapsed_us=${note.elapsedUs}") }
        }
        repeat(refusals) { emit("refused", refused[it]) }
        repeat(delays) { emit("queued", delayed[it]) }
    }
}
