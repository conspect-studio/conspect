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

    private val iso3 by lazy {
        java.util.Locale.getISOLanguages().associateBy { java.util.Locale(it).isO3Language }
    }

    /** Readable English name for a BCP-47 / ISO 639 tag ("en", "eng", "es-MX"), or null when unknown/undetermined. */
    fun languageName(tag: String?): String? {
        val t = tag?.trim()?.replace('_', '-')?.takeIf { it.isNotEmpty() } ?: return null
        val primary = t.substringBefore('-').lowercase()
        if (primary == "und" || primary == "zxx" || primary == "mis" || primary == "mul") return null
        val code = if (primary.length == 3) iso3[primary] ?: return null else primary
        val name = java.util.Locale(code).getDisplayLanguage(java.util.Locale.ENGLISH)
        return name.takeIf { it.isNotBlank() && !it.equals(code, ignoreCase = true) }
    }

    /** "English — Main": language first, then the engine's slot name when it adds information. */
    fun audioRowLabel(index: Int, playerLanguage: String?, slotName: String?, slotLanguage: String?): String {
        val lang = languageName(playerLanguage) ?: languageName(slotLanguage)
        val name = slotName?.takeIf { it.isNotBlank() && !it.equals(lang, ignoreCase = true) }
        return when {
            lang != null && name != null -> "$lang \u2014 $name"
            lang != null -> lang
            name != null -> name
            else -> "Audio ${index + 1}"
        }
    }

    fun subtitleRowLabel(index: Int, language: String?): String = languageName(language) ?: "Subtitles ${index + 1}"

    /** Audio rows for the player's groups; engine names/languages are only used when the counts line up. */
    fun audioRows(playerLanguages: List<String?>, slots: List<AudioSlot>): List<String> {
        val trust = slots.size == playerLanguages.size
        return playerLanguages.mapIndexed { i, l ->
            audioRowLabel(i, l, if (trust) slots[i].name else null, if (trust) slots[i].language else null)
        }
    }
}
