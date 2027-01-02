package studio.conspect.cast.tv.live.service

/**
 * How a camera switch is made (lead, correction 2). Many phones refuse two open cameras. Where
 * CameraManager.getConcurrentCameraIds (API 30+) lists a set holding both, the new camera opens while the old one
 * still delivers, and the old one closes after the new one's first frame: no gap. Otherwise the old one closes
 * first, the new one opens, and the gap is counted. With the paced fan-out both encoders repeat the last picture
 * through it, so the streams keep their rate. A failure falls back to the previous camera as now (CameraSwitch).
 */
internal object SwitchPlan {
    enum class Way { OVERLAP, CLOSE_THEN_OPEN }

    fun way(from: String, to: String, concurrent: List<Set<String>>): Way =
        if (concurrent.any { from in it && to in it }) Way.OVERLAP else Way.CLOSE_THEN_OPEN

    /** The gap a switch left, in frames at [fps]: from the old camera's last frame to the new one's first. */
    fun gapFrames(lastOldNs: Long, firstNewNs: Long, fps: Int): Int =
        if (firstNewNs <= lastOldNs) 0 else ((firstNewNs - lastOldNs) * fps / 1_000_000_000L).toInt().coerceAtLeast(0)
}
