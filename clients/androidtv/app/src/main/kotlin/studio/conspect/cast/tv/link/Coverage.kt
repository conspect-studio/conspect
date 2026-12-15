package studio.conspect.cast.tv.link

/**
 * Evidence that every vertical pixel of each review row was actually inside the viewport at some point. A row taller
 * than the viewport is read only when its observed spans join up with no gap, from its top edge to its bottom edge.
 * Pure and layout-free so the rule is testable; [reset] on any offer or layout change (old evidence no longer maps).
 */
class Coverage {
    private val spans = HashMap<ReviewItem, MutableList<IntRange>>()
    private val heights = HashMap<ReviewItem, Int>()

    fun reset() { spans.clear(); heights.clear() }

    /** [top]..[bottom] are the row's own coordinates that are currently visible (clamped to the row). */
    fun observe(item: ReviewItem, rowHeight: Int, top: Int, bottom: Int) {
        if (rowHeight <= 0) return
        if (heights.put(item, rowHeight) != rowHeight) spans.remove(item)
        val a = top.coerceAtLeast(0); val b = bottom.coerceAtMost(rowHeight)
        if (b <= a) return
        spans.getOrPut(item) { mutableListOf() }.add(a until b)
    }

    fun isRead(item: ReviewItem): Boolean {
        val h = heights[item] ?: return false
        var reach = 0
        for (r in spans[item].orEmpty().sortedBy { it.first }) {
            if (r.first > reach) return false
            reach = maxOf(reach, r.last + 1)
        }
        return reach >= h
    }
}
