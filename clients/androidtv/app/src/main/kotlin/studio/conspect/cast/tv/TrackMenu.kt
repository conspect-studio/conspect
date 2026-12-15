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
     * Bottom edge (list coordinates) of the whole-row window starting at [y]: the end of the last span that fits wholly,
     * or the end of the content when it all fits. The viewport is clipped to here, so the slack below it is empty and
     * never a row fragment.
     */
    fun visibleBottom(spans: List<Span>, content: Int, viewport: Int, y: Int): Int {
        val limit = y + viewport
        if (limit >= content) return spans.maxOfOrNull { it.bottom } ?: content
        return spans.filter { it.bottom <= limit && it.bottom > y }.maxOfOrNull { it.bottom } ?: limit
    }

    /** A scroll position that starts a window: an anchor (the first one is the very top), reachable within the range. */
    private fun start(a: Int, first: Int, max: Int) = if (a <= first) 0 else minOf(a, max)

    private fun starts(spans: List<Span>, content: Int, viewport: Int): List<Int> {
        val a = anchors(spans)
        val first = a.firstOrNull() ?: 0
        val max = maxScroll(content, viewport)
        return (a.map { start(it, first, max) } + 0).distinct().sorted()
    }

    /**
     * Scroll delta to the whole-row window nearest to [y] that shows the rectangle [rectTop, rectBottom] wholly (top and
     * bottom edges both on row boundaries). 0 when the current window already does. Pure: depends only on its inputs, so
     * a resize or font change simply recomputes, and a mid-row position left by a clamp is corrected.
     */
    fun scrollDelta(spans: List<Span>, content: Int, viewport: Int, y: Int, rectTop: Int, rectBottom: Int): Int {
        val best = starts(spans, content, viewport)
            .filter { it <= rectTop && visibleBottom(spans, content, viewport, it) >= rectBottom }
            .minWithOrNull(compareBy({ kotlin.math.abs(it - y) }, { it }))
            ?: minOf(rectTop, maxScroll(content, viewport))
        return best - y
    }

    /** Where a page scroll (any accessibility scroll action or paging key) from [y] lands: a whole-row window. */
    fun pageTarget(spans: List<Span>, content: Int, viewport: Int, y: Int, forward: Boolean): Int {
        val a = anchors(spans)
        val first = a.firstOrNull() ?: 0
        val max = maxScroll(content, viewport)
        if (forward) {
            val hidden = spans.firstOrNull { it.bottom > visibleBottom(spans, content, viewport, y) } ?: return y
            val t = a.lastOrNull { it <= hidden.top && it > y } ?: hidden.top
            return maxOf(y, start(t, first, max))
        }
        val s = starts(spans, content, viewport)
        val t = s.firstOrNull { it < y && visibleBottom(spans, content, viewport, it) >= y } ?: s.lastOrNull { it < y } ?: return y
        return t
    }

    /** True for a forward/down page action, false for backward/up, null for any other accessibility action. */
    fun pageForward(action: Int): Boolean? = when (action) {
        android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, android.R.id.accessibilityActionScrollDown -> true
        android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD, android.R.id.accessibilityActionScrollUp -> false
        else -> null
    }

    /** Extra bottom padding that makes the end of the scroll range an anchor (the last page starts on a whole row). */
    fun endPadding(spans: List<Span>, baseContent: Int, viewport: Int): Int {
        val need = baseContent - viewport
        if (need <= 0) return 0
        val boundary = anchors(spans).firstOrNull { it >= need } ?: return 0
        return boundary - need
    }

    /** Rows not wholly inside the visible window ending at [visibleBottom] (list coordinates); the number the footer shows. */
    fun hiddenBelow(rowBottoms: List<Int>, visibleBottom: Int): Int = rowBottoms.count { it > visibleBottom + 1 }
}
