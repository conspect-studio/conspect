package studio.conspect.cast.tv.live.media

import java.util.concurrent.locks.ReentrantLock

/** Synthetic offers only. Capture into fixed storage; contention discards diagnostics, never frames. */
internal class InputPressure {
    private class Slot {
        @Volatile var busy = false
        var n = 0L
        var ns = 0L
        var arrivalUs = 0L
        var stampUs = 0L
        var durationUs = 0L
        var queued = false
    }

    private val lock = ReentrantLock()
    private val slots = Array(4) { Slot() }
    private val notes = Array(24) { Slot() }
    @Volatile private var used = 0
    private var flushed = false
    private var previousNs = 0L
    private var previousPts = 0L
    private var count = 0L

    fun arrived(nowNs: Long, ptsUs: Long): Int {
        if (used == notes.size || !lock.tryLock()) return -1
        try {
            val index = slots.indexOfFirst { !it.busy }
            if (index < 0) return -1
            val slot = slots[index]
            slot.busy = true
            slot.n = ++count
            slot.ns = nowNs
            slot.arrivalUs = if (count == 1L) 0 else (nowNs - previousNs) / 1_000
            slot.stampUs = if (count == 1L) 0 else ptsUs - previousPts
            previousNs = nowNs
            previousPts = ptsUs
            return index
        } finally { lock.unlock() }
    }

    fun finish(index: Int, nowNs: Long, queued: Boolean, observe: Boolean = true) {
        if (index < 0) return
        val slot = slots[index]
        // Release ownership even if another offer is sampling; only this owner writes this slot until release.
        try {
            if (!observe || !lock.tryLock()) return
            try {
                val duration = (nowNs - slot.ns) / 1_000
                if (used == notes.size || (queued && duration < 50_000 && slot.arrivalUs < 50_000)) return
                val note = notes[used++]
                note.n = slot.n; note.ns = slot.ns; note.arrivalUs = slot.arrivalUs; note.stampUs = slot.stampUs
                note.durationUs = duration; note.queued = queued
            } finally { lock.unlock() }
        } finally { slot.busy = false }
    }

    /** Encoder handler after the input gate drains: no producer can still record. */
    fun flush(nowNs: Long, log: (String) -> Unit) {
        if (flushed) return
        flushed = true
        repeat(used) { i ->
            val n = notes[i]
            runCatching { log("input_pressure n=${n.n} queued=${n.queued} age_us=${(nowNs - n.ns) / 1_000} " +
                "post_fanout_ingress_delta_us=${n.arrivalUs} pts_delta_us=${n.stampUs} admission_us=${n.durationUs}") }
        }
    }
}
