package studio.conspect.cast.tv.live.media

/**
 * The rig's GL path, pure (lead, on 4e4a68f1: wiring behind glPath, default off). Which pools to allocate before
 * the first frame, how deep the ISO queue is within the memory budget, and the counters' log words.
 * - Without an ISO: one [SlotPool.LIVE] pool at the live size for live, the next live of a hand-off and the
 *   preview (depth 1 each).
 * - With an ISO at the start: [IsoPlan.poolsFor] (one [SlotPool.MAIN] pool up to 1080p, else ISO + LIVE), allocated
 *   with the rest before the first frame.
 * - An ISO that starts later (a new take after a fault): its own [SlotPool.ISO] pool, allocated off the ingest
 *   thread ([GlFanOut.addPool]), so live is not stalled.
 * - The ISO depth covers [IsoPlan.UNMEASURED_STALL_MS] when the budget allows, else the deepest that fits, at least
 *   [IsoPlan.MIN_DEPTH]. The ISO is never refused for memory here: over budget is logged with the numbers.
 */
internal object GlPlan {
    /** ActivityManager.MemoryInfo at one moment. */
    data class Memory(val availBytes: Long, val thresholdBytes: Long, val lowMemory: Boolean)

    /** MemoryInfo now, or null (in doubt) when the service is not there. */
    fun memoryOf(context: android.content.Context): Memory? = runCatching {
        val am = context.getSystemService(android.app.ActivityManager::class.java) ?: return null
        val mi = android.app.ActivityManager.MemoryInfo().also(am::getMemoryInfo)
        Memory(mi.availMem, mi.threshold, mi.lowMemory)
    }.getOrNull()

    /** Live, the next live of a hand-off, the preview. */
    private val LIVE_DEPTHS = listOf(1, 1, 1)

    data class Pools(
        val pools: List<SlotPool>,
        /** Pool the live encoders and the preview draw from. */
        val livePool: String,
        /** Pool the ISO draws from (null: no ISO at the start). */
        val isoPool: String?,
        val isoDepth: Int,
        /** The budget the depth was chosen in (null: no MemoryInfo, in doubt). */
        val budget: Long?,
        val overBudget: Boolean,
    ) {
        val bytes: Long get() = pools.sumOf { it.bytes }
    }

    fun livePool(w: Int, h: Int) = SlotPool(SlotPool.LIVE, w, h, FrameQueues.needed(LIVE_DEPTHS))

    /** The deepest ISO queue within [budget] ([bytesAt] the pools' bytes at a depth), and whether even the least is over. */
    fun depthWithin(budget: Long?, fps: Int, bytesAt: (Int) -> Long): Pair<Int, Boolean> {
        val most = IsoPlan.depthFor(IsoPlan.UNMEASURED_STALL_MS, fps)
        if (budget == null) return most to false
        val d = (IsoPlan.MIN_DEPTH..most).lastOrNull { bytesAt(it) <= budget }
        return if (d != null) d to false else IsoPlan.MIN_DEPTH to true
    }

    private fun budget(m: Memory?) = m?.let { IsoPlan.budgetFrom(it.availBytes, it.thresholdBytes, it.lowMemory) }

    /** The pools before the first frame: live at [live] (w, h, fps), and the ISO at [iso] when the take starts now. */
    fun atStart(live: Triple<Int, Int, Int>, iso: Triple<Int, Int, Int>?, memory: Memory?): Pools {
        if (iso == null) return Pools(listOf(livePool(live.first, live.second)), SlotPool.LIVE, null, 0, budget(memory), false)
        val b = budget(memory)
        val (depth, over) = depthWithin(b, iso.third) { d -> IsoPlan.poolsFor(iso.first, iso.second, d, live).sumOf { it.bytes } }
        val pools = IsoPlan.poolsFor(iso.first, iso.second, depth, live)
        val names = pools.map { it.name }
        return Pools(pools, if (SlotPool.LIVE in names) SlotPool.LIVE else SlotPool.MAIN,
            if (SlotPool.ISO in names) SlotPool.ISO else SlotPool.MAIN, depth, b, over)
    }

    /** An ISO that starts while the live pool is running: its own pool, and the depth in it. */
    fun later(iso: Triple<Int, Int, Int>, memory: Memory?): Pair<SlotPool, Pools> {
        val b = budget(memory)
        val (depth, over) = depthWithin(b, iso.third) { d -> SlotPool(SlotPool.ISO, iso.first, iso.second, FrameQueues.needed(listOf(d))).bytes }
        val pool = SlotPool(SlotPool.ISO, iso.first, iso.second, FrameQueues.needed(listOf(depth)))
        return pool to Pools(listOf(pool), SlotPool.LIVE, SlotPool.ISO, depth, b, over)
    }

    private fun mb(b: Long?) = b?.let { it shr 20 }?.toString() ?: "-"

    /** One log line for an allocation: what was asked, the budget, the reserve kept, availMem before and after. */
    fun allocLine(what: String, p: Pools, before: Memory?, after: Memory?): String =
        "gl pools $what ${p.pools.joinToString("+") { "${it.name}:${it.w}x${it.h}x${it.slots}" }} pool_mb=${mb(p.bytes)} " +
            "iso_depth=${p.isoDepth} budget_mb=${mb(p.budget)} reserve_mb=${mb(IsoPlan.RESERVE)} over_budget=${p.overBudget} " +
            "avail_before_mb=${mb(before?.availBytes)} avail_after_mb=${mb(after?.availBytes)} " +
            "still_safe=${after?.let { IsoPlan.stillSafe(it.availBytes, it.thresholdBytes, it.lowMemory) } ?: "-"}"

    /** A stream's counters: shown, repeated, superseded (paced), dropped from its queue, and its stall. */
    fun streamWords(name: String, pace: Triple<Long, Long, Long>?, counts: FrameQueues.Counts?, maxDrawMs: Long?, stallMs: Long?): String =
        "$name:shown=${pace?.first ?: "-"},repeats=${pace?.second ?: "-"},superseded=${pace?.third ?: "-"}," +
            "queued=${counts?.queued ?: "-"},dropped=${counts?.dropped ?: "-"},stall_ms=${maxOf(maxDrawMs ?: 0, stallMs ?: 0)}"
}
