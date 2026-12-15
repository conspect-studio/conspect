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

    /** One selectable line: primary label, optional language code shown beside it, and whether it is playing. */
    data class Row(val label: String, val code: String?, val selected: Boolean)

    data class Language(val name: String, val code: String?)

    private val iso3to2: Map<String, String> by lazy {
        java.util.Locale.getISOLanguages().associateBy { java.util.Locale(it).getISO3Language() }
    }

    /** Readable English name plus the tag, or the raw tag alone when it is unknown; null when there is no language. */
    fun language(tag: String?): Language? {
        val t = tag?.trim()?.lowercase()
        if (t.isNullOrEmpty() || t == "und") return null
        val base = t.substringBefore('-').substringBefore('_')
        val two = if (base.length == 3) iso3to2[base] ?: base else base
        val name = java.util.Locale(two).getDisplayLanguage(java.util.Locale.ENGLISH)
        return if (name.isBlank() || name.equals(two, ignoreCase = true)) Language(t, null) else Language(name, t)
    }

    fun audioRows(playerLanguages: List<String?>, slots: List<AudioSlot>, selected: Int): List<Row> {
        val trust = slots.size == playerLanguages.size
        return playerLanguages.mapIndexed { i, tag ->
            val lang = language(tag)
            val label = when {
                trust -> slots[i].name
                lang != null -> lang.name
                else -> "Audio ${i + 1}"
            }
            Row(label, lang?.code, i == selected)
        }
    }

    /** "Off" first, then one row per text group; `selected` is the selected text group index, or -1 for none. */
    fun subtitleRows(languages: List<String?>, selected: Int): List<Row> =
        listOf(Row("Off", null, selected < 0)) + languages.mapIndexed { i, tag ->
            val lang = language(tag)
            Row(lang?.name ?: "Subtitles ${i + 1}", lang?.code, i == selected)
        }

    fun describe(group: String, row: Row): String = "$group: ${row.label}, " + if (row.selected) "selected" else "not selected"

    fun moreBelow(hidden: Int): String? = if (hidden > 0) "$hidden more below" else null
}
