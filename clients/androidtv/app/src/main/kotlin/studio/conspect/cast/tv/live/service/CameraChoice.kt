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

    /**
     * How the camera keeps [fps] (lead, #1156), in this order:
     * - an exact [fps, fps] AE range: [RatePlan.range] only;
     * - else, with MANUAL_SENSOR: the widest range containing [fps] for AE, with the exposure time capped at 1/fps
     *   ([RatePlan.maxExposureNs]) so a dark scene raises the sensitivity, not the frame time;
     * - else: the range ending at [fps] with the highest floor (or the narrowest containing it); the camera may slow
     *   in low light, and [RatePlan.mayDrop] makes the screen say so when the delivered rate falls.
     */
    data class RatePlan(val range: Pair<Int, Int>, val maxExposureNs: Long?, val mayDrop: Boolean)

    fun ratePlan(ranges: List<Pair<Int, Int>>, fps: Int, manualSensor: Boolean): RatePlan {
        ranges.firstOrNull { it.first == fps && it.second == fps }?.let { return RatePlan(it, null, false) }
        val frameNs = 1_000_000_000L / fps
        if (manualSensor) {
            val r = ranges.filter { fps in it.first..it.second }.maxByOrNull { it.second - it.first } ?: (fps to fps)
            return RatePlan(r, frameNs, false)
        }
        return RatePlan(fpsRange(ranges, fps) ?: (fps to fps), null, true)
    }

    /** CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES_MANUAL_SENSOR. */
    const val MANUAL_SENSOR = 1

    /**
     * The screen's line when the camera delivers fewer frames than the configured rate, or null (lead, run
     * 51983225529: the app does not know why a camera is slow). [lowLight] only when the capture result shows it:
     * the exposure takes at least [EXPOSURE_FULL] of the frame period, so the camera cannot be faster.
     */
    fun slowCamera(deliveredFps: Double, fps: Int, exposureNs: Long?): String? {
        if (deliveredFps >= fps * SLOW_BELOW) return null
        val dark = exposureNs != null && exposureNs >= EXPOSURE_FULL * 1_000_000_000.0 / fps
        return "Camera is slow: ${deliveredFps.toInt()} fps" + if (dark) " · low light" else ""
    }

    /** The words before run 51983225529; no longer shown (removed with its test in the next commit). */
    fun lowLight(deliveredFps: Double, fps: Int): String? =
        if (deliveredFps < fps * 0.9) "Low light: camera gives ${deliveredFps.toInt()} fps" else null

    /** Slower than this share of the rate counts as slow. */
    const val SLOW_BELOW = 0.9
    const val EXPOSURE_FULL = 0.9

    /** Sizes the camera can deliver at [fps] ([minFrameNs] per size, 0 when unknown counts as able). */
    fun atRate(sizes: List<Pair<Int, Int>>, minFrameNs: (Pair<Int, Int>) -> Long, fps: Int): List<Pair<Int, Int>> =
        sizesForRate(sizes, minFrameNs, fps).sizes

    /** [sizes] at the rate, and whether any reached it ([reached] false: the fastest sizes, and the caller says so). */
    data class AtRate(val sizes: List<Pair<Int, Int>>, val reached: Boolean)

    /**
     * Sizes that give [fps]. None does (lead): the sizes with the shortest minimum frame time, the fastest this
     * camera has, never a slower one; [AtRate.reached] false so the camera says it.
     */
    fun sizesForRate(sizes: List<Pair<Int, Int>>, minFrameNs: (Pair<Int, Int>) -> Long, fps: Int): AtRate {
        val able = sizes.filter { minFrameNs(it) <= 1_000_000_000L / fps }
        if (able.isNotEmpty() || sizes.isEmpty()) return AtRate(able, true)
        val fastest = sizes.minOf(minFrameNs)
        return AtRate(sizes.filter { minFrameNs(it) == fastest }, false)
    }

    /**
     * A camera the live path can use (lead): it is BACKWARD_COMPATIBLE (a depth-only or logical-only camera is not)
     * and lists at least one YUV_420_888 output size. [capabilities] null (unreadable) is not usable.
     */
    fun usable(capabilities: IntArray?, yuvSizes: Int): Boolean =
        capabilities != null && BACKWARD_COMPATIBLE in capabilities && yuvSizes > 0

    /** CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES_BACKWARD_COMPATIBLE (kept here so the rule stays pure). */
    const val BACKWARD_COMPATIBLE = 0
}

/**
 * A slow camera is said only once it has lasted (lead: not for a short dip). The camera's rate comes every 5 s
 * ([CameraRate]); the line shows after it has been slow for [SHOW_AFTER_MS] (two periods in a row) and goes once a
 * period is back at the rate. Pure.
 */
internal class SlowCameraNote(private val fps: Int) {
    private var slowSinceMs: Long? = null
    var line: String? = null
        private set

    fun period(deliveredFps: Double, exposureNs: Long?, nowMs: Long): String? {
        val words = CameraChoice.slowCamera(deliveredFps, fps, exposureNs)
        if (words == null) { slowSinceMs = null; line = null; return null }
        val since = slowSinceMs ?: (nowMs - PERIOD_MS).also { slowSinceMs = it }
        line = if (nowMs - since >= SHOW_AFTER_MS) words else null
        return line
    }

    companion object {
        const val PERIOD_MS = 5_000L
        const val SHOW_AFTER_MS = 10_000L
    }
}
