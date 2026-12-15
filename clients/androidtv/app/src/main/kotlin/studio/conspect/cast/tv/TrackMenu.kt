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

    /**
     * One child of the track list in list coordinates. A span is an *anchor* when a scroll position may start on it:
     * a group heading, or a row that does not directly follow a heading (the first row of a group is reached through
     * its heading, so the heading is never cut off above it).
     */
    data class Span(val top: Int, val bottom: Int, val anchor: Boolean)

    private fun anchors(spans: List<Span>) = spans.filter { it.anchor }.map { it.top }

    fun maxScroll(content: Int, viewport: Int) = maxOf(0, content - viewport)

    /**
     * Scroll delta that brings the rectangle [rectTop, rectBottom] wholly into view and leaves the window starting on an
     * anchor, so no row is ever cut at either edge. 0 when it is already wholly visible. Pure: the same inputs always
     * give the same answer, whatever the previous scroll was.
     */
    fun scrollDelta(spans: List<Span>, content: Int, viewport: Int, y: Int, rectTop: Int, rectBottom: Int): Int {
        if (rectTop >= y && rectBottom <= y + viewport) return 0
        val a = anchors(spans)
        val target = if (rectBottom > y + viewport) {
            val need = rectBottom - viewport
            a.firstOrNull { it >= need && it <= rectTop } ?: rectTop
        } else {
            a.lastOrNull { it <= rectTop } ?: rectTop
        }
        val first = a.firstOrNull() ?: 0
        val clamped = if (target <= first) 0 else minOf(target, maxScroll(content, viewport))
        return clamped - y
    }

    /** Where a page scroll (accessibility or paging key) from [y] lands: a whole-row window, forward or back. */
    fun pageTarget(spans: List<Span>, content: Int, viewport: Int, y: Int, forward: Boolean): Int {
        val a = anchors(spans)
        val max = maxScroll(content, viewport)
        val first = a.firstOrNull() ?: 0
        val target = if (forward) {
            a.lastOrNull { it > y && it <= y + viewport } ?: a.firstOrNull { it > y } ?: y
        } else {
            a.firstOrNull { it >= y - viewport && it < y } ?: a.lastOrNull { it < y } ?: y
        }
        return if (target <= first) 0 else minOf(target, max)
    }

    /** Extra bottom padding that makes the end of the scroll range an anchor (the last page starts on a whole row). */
    fun endPadding(spans: List<Span>, baseContent: Int, viewport: Int): Int {
        val need = baseContent - viewport
        if (need <= 0) return 0
        val boundary = anchors(spans).firstOrNull { it >= need } ?: return 0
        return boundary - need
    }

    /** Rows partly or wholly below the viewport [y, y + viewport]; the number the footer shows. */
    fun hiddenBelow(rowBottoms: List<Int>, y: Int, viewport: Int): Int = rowBottoms.count { it > y + viewport + 1 }
}
