package studio.conspect.cast.tv.live.service

/**
 * Which camera the live screen uses, and what a camera switch does (lead, #1070: Switch is a basic function). Pure:
 * the device's camera list is an input.
 */
internal data class Cam(val id: String, val front: Boolean)

internal object CameraChoice {
    /** The back camera first (a phone on a stand faces the scene), else the first listed. */
    fun initial(cams: List<Cam>): String? = (cams.firstOrNull { !it.front } ?: cams.firstOrNull())?.id

    /** A switch only exists with two cameras or more (a one-camera device shows no enabled Switch). */
    fun switchable(cams: List<Cam>): Boolean = cams.size >= 2

    /** The other side first (back to front, front to back), else the next one listed; the same id with one camera. */
    fun next(cams: List<Cam>, current: String?): String? {
        if (cams.isEmpty()) return null
        val now = cams.firstOrNull { it.id == current } ?: return initial(cams)
        if (cams.size < 2) return now.id
        return (cams.firstOrNull { it.front != now.front } ?: cams[(cams.indexOf(now) + 1) % cams.size]).id
    }

    /**
     * The AE target range that keeps the configured rate (lead: the rate after a switch is the configured one, never
     * lower: #1156): exactly [fps, fps] if offered, else the range ending at [fps] with the highest floor, else the
     * narrowest range containing [fps]; null when the camera offers nothing containing it (the caller keeps
     * [fps, fps] and the camera says what it can).
     */
    fun fpsRange(ranges: List<Pair<Int, Int>>, fps: Int): Pair<Int, Int>? =
        ranges.firstOrNull { it.first == fps && it.second == fps }
            ?: ranges.filter { it.second == fps }.maxByOrNull { it.first }
            ?: ranges.filter { fps in it.first..it.second }.minByOrNull { it.second - it.first }

    /** Sizes the camera can deliver at [fps] ([minFrameNs] per size, 0 when unknown counts as able). */
    fun atRate(sizes: List<Pair<Int, Int>>, minFrameNs: (Pair<Int, Int>) -> Long, fps: Int): List<Pair<Int, Int>> {
        val able = sizes.filter { minFrameNs(it) <= 1_000_000_000L / fps }
        return able.ifEmpty { sizes }
    }
}
