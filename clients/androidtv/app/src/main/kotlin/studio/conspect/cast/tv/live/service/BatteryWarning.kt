package studio.conspect.cast.tv.live.service

/**
 * Low battery while live: warn, never stop (lead, #1070: only the user's stop or the phone dying ends a broadcast).
 * Pure. Each threshold ([LEVELS]) is announced once while unplugged; a drop past several at once announces only the
 * lowest. Plugging in withdraws the warning and re-arms every threshold.
 */
internal class BatteryWarning {
    companion object {
        val LEVELS = listOf(15, 10, 5)

        /** The live screen's line (never covers Stop: it is the banner above the buttons). */
        fun screenText(percent: Int) = "Battery $percent % · live continues until the phone switches off · plug in"
    }

    /** The level shown now (the battery percent), or null: unplugged at or under the first threshold only. */
    var showing: Int? = null
        private set
    private val said = HashSet<Int>()

    /** Returns the threshold newly crossed (post the away alert), or null. Charging clears [showing] and re-arms. */
    fun update(percent: Int, charging: Boolean): Int? {
        if (charging || percent !in 0..100) { showing = null; said.clear(); return null }
        val level = LEVELS.lastOrNull { percent <= it } ?: run { showing = null; return null }
        showing = percent
        if (level in said) return null
        LEVELS.filter { it >= level }.forEach { said += it }
        return level
    }
}

/**
 * The battery broadcast's extras as (percent, on power); unknown reads as full and unplugged (pure). On power is
 * EXTRA_PLUGGED only: 'dumpsys battery unplug' leaves EXTRA_STATUS as it was, and a full phone on its charger is
 * not on its own battery either.
 */
internal object BatteryLevel {
    fun of(level: Int, scale: Int, plugged: Int): Pair<Int, Boolean> {
        val pct = if (unknown(level, scale)) 100 else level * 100 / scale
        return pct to (plugged != 0)
    }

    /** No usable level: missing extras, scale 0, or a level outside 0..scale. */
    fun unknown(level: Int, scale: Int): Boolean = level < 0 || scale <= 0 || level > scale
}
