package studio.conspect.cast.tv.live.media

/**
 * Per-stage time on the frame path (lead, run 775f24d0: hand_max_ms 200-490 at 8-12 fps, and 122 ISO frames dropped
 * for want of a free encoder input; which stage takes the time?). Each stage keeps count, sum and max until [drain],
 * which the camera's rate line appends once per period. Diagnostics only: numbers, no ids, tokens or URLs.
 */
internal class MediaStages(private val nowNs: () -> Long = System::nanoTime) {
    private var lastDrainNs = Long.MIN_VALUE
    private val count = HashMap<String, Long>()
    private val sumNs = HashMap<String, Long>()
    private val maxNs = HashMap<String, Long>()

    @Synchronized fun add(stage: String, ns: Long) {
        count[stage] = (count[stage] ?: 0) + 1
        sumNs[stage] = (sumNs[stage] ?: 0) + ns
        maxNs[stage] = maxOf(maxNs[stage] ?: 0, ns)
    }

    /** Counts an event with no duration (a drop, an empty input queue). */
    @Synchronized fun tick(stage: String) { count[stage] = (count[stage] ?: 0) + 1 }

    /** "stage=n/avg_ms/max_ms;..." (iso_depth: frames in the encoder, as n/avg/max) sorted by stage (a tick alone: "stage=n"), then cleared. */
    @Synchronized fun drain(): String {
        val out = count.keys.sorted().joinToString(";") { k ->
            val n = count[k] ?: 0
            val s = sumNs[k]
            if (s == null) "$k=$n" else "$k=$n/${"%.1f".format(java.util.Locale.ROOT, s / 1e6 / maxOf(1, n))}/${"%.1f".format(java.util.Locale.ROOT, (maxNs[k] ?: 0) / 1e6)}"
        }
        count.clear(); sumNs.clear(); maxNs.clear()
        lastDrainNs = nowNs()
        return out
    }

    /**
     * Lead, run 51940751639: the pattern-source legs (background, combined, iso-kill) had no camera rate line, so
     * nothing drained the stages and every one reported 0 periods. The encoders call this on each output: when
     * nobody drained for [orphanNs] (no camera line), it drains here and [log] gets "stages period_ms=.. stages=..".
     * With a camera its line drains every 5 s first, so this stays silent.
     */
    fun drainIfOrphaned(log: (String) -> Unit, orphanNs: Long = 5_500_000_000L) {
        val line = synchronized(this) {
            val now = nowNs()
            if (lastDrainNs == Long.MIN_VALUE) { lastDrainNs = now; return }
            val since = now - lastDrainNs
            if (since < orphanNs) return
            val s = drain()
            if (s.isEmpty()) return
            "stages period_ms=${since / 1_000_000} stages=$s"
        }
        log(line)
    }

    companion object {
        val frames = MediaStages()
        /** The encoder-side line (tag LiveStages): never takes a source down. */
        fun orphanLine(line: String) { runCatching { android.util.Log.i("LiveStages", line) } }
    }
}

/** A software codec (API 29 reports it; before, the platform's software names). */
internal fun codecIsSoftware(c: android.media.MediaCodec): Boolean = runCatching {
    if (android.os.Build.VERSION.SDK_INT >= 29) c.codecInfo.isSoftwareOnly
    else c.name.startsWith("OMX.google.") || c.name.startsWith("c2.android.")
}.getOrDefault(false)
