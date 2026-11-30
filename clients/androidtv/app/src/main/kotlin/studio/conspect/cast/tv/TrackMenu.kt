package studio.conspect.cast.tv

/**
 * Pure logic of the TV track menu (audio and text), unit-testable without a player. MPEG-TS carries a language
 * but no title per audio stream, so the engine's slot names (ladder answer `attach.audio`, PMT order) are mapped
 * onto the player's audio groups by index; when the counts differ the names are not trusted and the player's own
 * language label is used.
 */
object TrackMenu {
    /** Labels for the audio groups, in the player's order, given each group's language tag (or null). */
    fun audioLabels(playerLanguages: List<String?>, slots: List<AudioSlot>): List<String> {
        val trust = slots.size == playerLanguages.size
        return playerLanguages.mapIndexed { i, lang ->
            when {
                trust -> slots[i].name
                !lang.isNullOrBlank() && lang != "und" -> lang
                else -> "Audio ${i + 1}"
            }
        }
    }
}
