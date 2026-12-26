package studio.conspect.cast.tv.live.media

/**
 * What a camera can deliver (lead, #1070 GL outline (c)), read once from CameraCharacteristics. It is pure data;
 * [readCameraCaps] fills it on the device.
 * [minFrameNs] holds the PRIVATE (SurfaceTexture) output sizes and their minimum frame duration.
 */
internal data class CameraCaps(
    val id: String,
    val front: Boolean,
    val minFrameNs: Map<Pair<Int, Int>, Long>,
    /** SENSOR_INFO_TIMESTAMP_SOURCE is REALTIME (BOOTTIME); otherwise UNKNOWN, with the offset measured per session. */
    val realtimeTimestamps: Boolean,
) {
    fun sizesAt(fps: Int): Set<Pair<Int, Int>> = minFrameNs.filterValues { it in 1..1_000_000_000L / fps }.keys
}

/**
 * One video encoder type (HEVC or AVC) as MediaCodecInfo reports it: how many may run at once, the macroblock
 * rate of its best performance point (16x16 blocks per second; 0 when it publishes none), the largest frame size,
 * and the top bitrate.
 */
internal data class EncoderCaps(
    val hevc: Boolean,
    val maxInstances: Int,
    val maxMacroblocksPerSecond: Long,
    val maxWidth: Int,
    val maxHeight: Int,
    val maxBitrate: Int,
) {
    /**
     * The top bitrate, if this encoder can take the ISO at w x h x fps while the live encoder runs alongside
     * (2 instances, and the combined macroblock rate within the best point); null otherwise. An encoder that
     * publishes no performance points is taken on trust: the stored trial decides (correction 6).
     */
    fun bitrateFor(w: Int, h: Int, fps: Int, live: Triple<Int, Int, Int>): Int? {
        if (maxInstances < 2 || w > maxWidth || h > maxHeight) return null
        if (maxMacroblocksPerSecond > 0 && mbps(w, h, fps) + mbps(live.first, live.second, live.third) > maxMacroblocksPerSecond) return null
        return maxBitrate
    }

    private fun mbps(w: Int, h: Int, fps: Int): Long = ((w + 15) / 16).toLong() * ((h + 15) / 16) * fps
}

/**
 * The ISO's format and the fan-out's queue depth for it (lead, #1070 GL outline (c), correction 5).
 * - The ISO queue must cover the longest encoder stall we expect: measured on this device (the stored trial)
 *   when there is a measurement, else [UNMEASURED_STALL_MS], because the emulator's software encoder peaked at
 *   hundreds of ms.
 * - Each slot is one RGBA frame at the ISO size. The whole pool (live, a hand-off's next live, ISO, preview, one
 *   being written) must fit the GPU budget.
 * - A size whose covering depth does not fit is passed over for the next size down. A deeper queue at 1080p
 *   (8 MB a slot) is better than 2 slots at 2160p (33 MB a slot).
 * The file queue behind the ISO encoder is separate and bounded by bytes (RigIsoRecorder): fsync never backs up
 * into the encoder, and an overflow there is reported as a gap.
 */
internal data class IsoPlan(val format: IsoFormat, val isoDepth: Int, val poolSlots: Int, val poolBytes: Long, val coversMs: Int) {
    companion object {
        const val UNMEASURED_STALL_MS = 500
        const val MIN_DEPTH = 2
        /** The streams other than the ISO, each depth 1: live, the next live of a hand-off, preview. */
        private val OTHERS = listOf(1, 1, 1)

        fun depthFor(stallMs: Int, fps: Int): Int = maxOf(MIN_DEPTH, (stallMs.toLong() * fps + 999).toInt() / 1000 + 1)

        fun slotBytes(w: Int, h: Int): Long = w.toLong() * h * 4

        /**
         * The best ISO the camera, the session, the encoders and the GPU budget all allow, or null.
         * [live] is the live encoder's largest (w, h, fps).
         * [measuredStallMs] is this device's worst ISO encoder stall from the stored trial, if any.
         */
        fun choose(
            camera: CameraCaps,
            encoders: List<EncoderCaps>,
            live: Triple<Int, Int, Int>,
            gpuBudgetBytes: Long,
            sessionOk: (Int, Int) -> Boolean = { _, _ -> true },
            measuredStallMs: Int? = null,
            fps: Int = 30,
        ): IsoPlan? {
            val depth = depthFor(measuredStallMs ?: UNMEASURED_STALL_MS, fps)
            val slots = FrameQueues.needed(OTHERS + depth)
            val fits = { w: Int, h: Int -> slots * slotBytes(w, h) <= gpuBudgetBytes }
            val f = IsoFormat.choose(
                camera.sizesAt(fps),
                { w, h -> fits(w, h) && sessionOk(w, h) },
                { hevc, w, h, r -> encoders.filter { it.hevc == hevc }.mapNotNull { it.bitrateFor(w, h, r, live) }.maxOrNull() },
                fps,
            ) ?: return null
            return IsoPlan(f, depth, slots, slots * slotBytes(f.width, f.height), (depth - 1) * 1000 / fps)
        }
    }
}
