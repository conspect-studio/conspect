package studio.conspect.cast.tv.live.ui

/**
 * The mic level as spoken (TalkBack), in three coarse words. The drawn meter has [steps] bars and repaints at 10 Hz;
 * the spoken text changes only when the word changes (run 775f24d0: a description that changed every 100 ms kept the
 * window from ever going idle). Pure.
 */
internal object MicLevelWords {
    fun coarse(level: Int, steps: Int): String = when {
        level <= 0 -> "silent"
        level * 3 <= steps -> "low"
        level * 3 <= steps * 2 -> "good"
        else -> "high"
    }
}
