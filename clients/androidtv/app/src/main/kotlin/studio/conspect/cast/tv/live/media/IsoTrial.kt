package studio.conspect.cast.tv.live.media

/**
 * The stored trial (lead, correction 6 and the notes on 7b61bfee). It runs once per device, camera and size,
 * never before every take, and its result is stored. It heats the phone and writes a file it then deletes, so the
 * screen says what it does ([SCREEN_TEXT]). It never starts on low battery or when warm ([mayStart]).
 * The result holds the worst ISO encoder stall ([StallMeter]: the longer of a blocked draw and a gap between
 * outputs), the frames the pacer repeated or the queues dropped, and the memory reserve that held.
 */
internal object IsoTrial {
    const val SECONDS = 10
    const val WARM_UP_S = 2
    const val MIN_BATTERY = 30
    /** PowerManager.THERMAL_STATUS_LIGHT: from here the phone is warm, and the trial waits. */
    const val WARM = 1
    const val SCREEN_TEXT = "Testing this phone's recording · 10 seconds, nothing is kept"

    data class Key(val device: String, val cameraId: String, val width: Int, val height: Int, val fps: Int) {
        fun text(): String = "$device|$cameraId|${width}x$height@$fps"
    }

    data class Result(val worstStallMs: Long, val repeats: Long, val dropped: Long, val reserveBytes: Long, val ok: Boolean) {
        fun text(): String = "stall=$worstStallMs|repeats=$repeats|dropped=$dropped|reserve=$reserveBytes|ok=$ok"
        companion object {
            fun parse(s: String): Result? = runCatching {
                val m = s.split('|').associate { it.substringBefore('=') to it.substringAfter('=') }
                Result(m.getValue("stall").toLong(), m.getValue("repeats").toLong(), m.getValue("dropped").toLong(),
                    m.getValue("reserve").toLong(), m.getValue("ok").toBooleanStrict())
            }.getOrNull()
        }
    }

    /** Null when the trial may start, else why not (shown, and the trial waits for a later chance). */
    fun mayStart(batteryPercent: Int?, charging: Boolean, thermal: Int?, live: Boolean, recording: Boolean): String? = when {
        live || recording -> "not while live or recording"
        (thermal ?: 0) >= WARM -> "the phone is warm"
        !charging && (batteryPercent ?: 0) < MIN_BATTERY -> "the battery is low"
        else -> null
    }

    /**
     * After the trial: ok when, after the warm-up, nothing was dropped at ingest or the ISO queue, the encoder gave
     * frames throughout, and the pacer had no superseded frames at 30. Repeats come from the camera and are reported,
     * not judged here.
     */
    fun judge(worstStallMs: Long, repeats: Long, ingestSkips: Long, isoDropped: Long, superseded: Long, reserveBytes: Long, outputs: Long): Result =
        Result(worstStallMs, repeats, ingestSkips + isoDropped, reserveBytes,
            ok = ingestSkips == 0L && isoDropped == 0L && superseded == 0L && outputs > 0)
}
