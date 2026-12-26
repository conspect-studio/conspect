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
    /** Sizes that give [fps]: a reported minimum frame duration up to 1 % over 1/fps still counts (33 333 334 ns). */
    fun sizesAt(fps: Int): Set<Pair<Int, Int>> = minFrameNs.filterValues { it in 1..(1_010_000_000L / fps) }.keys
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

/** One pool of [slots] RGBA slots at [w] x [h]: [ISO] (above 1080p), [LIVE] (live, hand-off, preview) or [MAIN]. */
internal data class SlotPool(val name: String, val w: Int, val h: Int, val slots: Int) {
    val bytes: Long get() = slots * IsoPlan.slotBytes(w, h)
    companion object { const val ISO = "iso"; const val LIVE = "live"; const val MAIN = FanOut.MAIN }
}

/**
 * The ISO's format and the fan-out's pools for it (lead, #1070 GL outline (c), correction 5, and the notes on
 * 7b61bfee).
 * - The ISO queue must cover the longest encoder stall we expect: measured on this device (the stored trial, from
 *   the encoder's own draw times, not from the queue) when there is a measurement, else [UNMEASURED_STALL_MS],
 *   because the emulator's software encoder peaked at hundreds of ms.
 * - Pools: an ISO above 1080p has its own pool of ISO-size slots (its queue, the one it draws, the one being
 *   written). Live, the next live of a hand-off and preview share a pool at the live size (2 slots each + 1 being
 *   written). At 1080p and below one pool at the ISO size holds everything.
 * - A size whose pools do not fit the budget is passed over for the next size down: a deeper queue at 1080p beats
 *   2 slots at 2160p.
 * - The budget ([budgetFrom]): Android has no GPU memory API, and availMem includes what Android keeps for itself.
 *   So nothing when MemoryInfo.lowMemory; else what is free above MemoryInfo.threshold plus a stated [RESERVE],
 *   capped at [BUDGET_CAP]. In doubt (low-RAM device, no MemoryInfo) [IN_DOUBT_MAX_HEIGHT] = 1080p at most. The
 *   pools are allocated and touched before the take, availMem is logged before and after, and [stillSafe] must hold
 *   after allocation, or the pools are released and the next size down is taken.
 *   onTrimMemory never touches a running take; it lowers the next take's budget ([afterTrim]).
 * The file queue behind the ISO encoder is separate and bounded by bytes (RigIsoRecorder): fsync never backs up
 * into the encoder, and an overflow there is reported as a gap.
 */
internal data class IsoPlan(val format: IsoFormat, val isoDepth: Int, val pools: List<SlotPool>, val coversMs: Int) {
    val poolSlots: Int get() = pools.sumOf { it.slots }
    val poolBytes: Long get() = pools.sumOf { it.bytes }

    companion object {
        const val UNMEASURED_STALL_MS = 500
        const val MIN_DEPTH = 2
        const val RESERVE = 512L shl 20
        const val BUDGET_CAP = 1L shl 30
        const val IN_DOUBT_MAX_HEIGHT = 1080
        /** The streams other than the ISO, each depth 1: live, the next live of a hand-off, preview. */
        private val OTHERS = listOf(1, 1, 1)

        fun depthFor(stallMs: Int, fps: Int): Int = maxOf(MIN_DEPTH, (stallMs.toLong() * fps + 999).toInt() / 1000 + 1)

        fun slotBytes(w: Int, h: Int): Long = w.toLong() * h * 4

        /** The pools for an ISO at w x h with [depth], live at [live]. */
        fun poolsFor(w: Int, h: Int, depth: Int, live: Triple<Int, Int, Int>): List<SlotPool> =
            if (h > 1080) listOf(
                SlotPool(SlotPool.ISO, w, h, FrameQueues.needed(listOf(depth))),
                SlotPool(SlotPool.LIVE, live.first, live.second, FrameQueues.needed(OTHERS)),
            ) else listOf(SlotPool(SlotPool.MAIN, w, h, FrameQueues.needed(OTHERS + depth)))

        /** The pools' budget from MemoryInfo at the start of the take; 0 when the system says memory is low. */
        fun budgetFrom(availBytes: Long, thresholdBytes: Long, lowMemory: Boolean): Long =
            if (lowMemory) 0 else (availBytes - thresholdBytes - RESERVE).coerceIn(0, BUDGET_CAP)

        /** After the pools are allocated and touched: still [RESERVE] above the low-memory threshold. */
        fun stillSafe(availAfter: Long, thresholdBytes: Long, lowMemory: Boolean): Boolean =
            !lowMemory && availAfter >= thresholdBytes + RESERVE

        /** After onTrimMemory at [level] (ComponentCallbacks2): the next take's budget. The running take is untouched. */
        fun afterTrim(budget: Long, level: Int): Long = when {
            level >= 15 -> budget / 2   // TRIM_MEMORY_RUNNING_CRITICAL and above
            level >= 10 -> budget * 3 / 4 // TRIM_MEMORY_RUNNING_LOW
            else -> budget
        }

        private fun encoderFor(encoders: List<EncoderCaps>, live: Triple<Int, Int, Int>) = { hevc: Boolean, w: Int, h: Int, r: Int ->
            encoders.filter { it.hevc == hevc }.mapNotNull { it.bitrateFor(w, h, r, live) }.maxOrNull()
        }

        /**
         * The stored trial (correction 6, lead's item 2): it runs at the best size the camera and encoders allow
         * with the deepest ISO queue the budget fits there (at least [MIN_DEPTH], at most the unmeasured rule's),
         * so 2160p is measured too. The stall it reports comes from the ISO encoder's own draw times
         * ([FanOut.maxDrawMs]), so a queue shorter than the stall does not shorten the measurement.
         */
        fun trial(
            camera: CameraCaps,
            encoders: List<EncoderCaps>,
            live: Triple<Int, Int, Int>,
            gpuBudgetBytes: Long,
            sessionOk: (Int, Int) -> Boolean = { _, _ -> true },
            fps: Int = 30,
            maxHeight: Int = 2160,
        ): IsoPlan? {
            val most = depthFor(UNMEASURED_STALL_MS, fps)
            val depthAt = { w: Int, h: Int ->
                (MIN_DEPTH..most).lastOrNull { d -> poolsFor(w, h, d, live).sumOf { it.bytes } <= gpuBudgetBytes } ?: 0
            }
            val f = IsoFormat.choose(
                camera.sizesAt(fps).filterTo(HashSet()) { it.second <= maxHeight },
                { w, h -> depthAt(w, h) >= MIN_DEPTH && sessionOk(w, h) }, encoderFor(encoders, live), fps,
            ) ?: return null
            val depth = depthAt(f.width, f.height)
            return IsoPlan(f, depth, poolsFor(f.width, f.height, depth, live), (depth - 1) * 1000 / fps)
        }

        /**
         * The best ISO the camera, the session, the encoders and the budget all allow, or null.
         * [live] is the live encoder's largest (w, h, fps); [measuredStallMs] this device's worst ISO encoder stall
         * from the stored trial, if any.
         */
        fun choose(
            camera: CameraCaps,
            encoders: List<EncoderCaps>,
            live: Triple<Int, Int, Int>,
            gpuBudgetBytes: Long,
            sessionOk: (Int, Int) -> Boolean = { _, _ -> true },
            measuredStallMs: Int? = null,
            fps: Int = 30,
            maxHeight: Int = 2160,
        ): IsoPlan? {
            val depth = depthFor(measuredStallMs ?: UNMEASURED_STALL_MS, fps)
            val fits = { w: Int, h: Int -> poolsFor(w, h, depth, live).sumOf { it.bytes } <= gpuBudgetBytes }
            val f = IsoFormat.choose(
                camera.sizesAt(fps).filterTo(HashSet()) { it.second <= maxHeight },
                { w, h -> fits(w, h) && sessionOk(w, h) }, encoderFor(encoders, live), fps,
            ) ?: return null
            return IsoPlan(f, depth, poolsFor(f.width, f.height, depth, live), (depth - 1) * 1000 / fps)
        }
    }
}
