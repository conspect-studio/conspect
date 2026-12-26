package studio.conspect.cast.tv.live.media

import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executor

/**
 * The rig's GL path (lead, on 4e4a68f1): the camera writes into one ingest SurfaceTexture, and each consumer is a
 * stream of the fan-out. LiveRig uses this only when it was given a [GlFanFactory] (glPath; default off), so the
 * YUV path stays the default until the GL path passes the emulator legs. Encoders are a type parameter (tested
 * with a fake fan and fake encoders).
 *
 * - Pools before the first frame ([start]): the live pool, and the ISO's when the take starts with the broadcast
 *   ([GlPlan.atStart]). The fan allocates and touches them on ingest before the camera gives a frame.
 * - Live encoders: paced streams at the live rate (one picture per output slot; repeats and superseded counted).
 *   A hand-off's next encoder is a second stream on the same pool.
 * - The ISO: an unpaced stream, each camera frame drawn once at its own sensor time, so the file carries the real
 *   timestamps. An ISO that starts while live runs ([attachIso] after a fault) takes the start pool when it has
 *   one, else its own pool allocated off the ingest thread ([GlFan.addPool]): live is never stalled for it.
 * - Preview: a stream like the others ([preview]); its surface going (home, recents, rotation, screen off) ends
 *   only that stream, and ingest and the encoders go on.
 * - Teardown of an encoder ([releaseEncoder]), on [releaser] and never on an encoder or rig thread: its stream's
 *   render thread ends and destroys its EGL surface first, and only then is the codec released.
 */
internal class GlRigPath<E : Any, S : Any>(
    private val factory: GlFanFactory<S>,
    private val releaser: Executor,
    private val releaseCodec: (E) -> Unit,
    private val memory: () -> GlPlan.Memory?,
    private val log: (String) -> Unit,
) {
    @Volatile var fan: GlFan<S>? = null
        private set
    @Volatile private var pools: GlPlan.Pools? = null
    /** The pool and depth an ISO takes now (from the start allocation, or a pool added later). */
    @Volatile private var isoPool: Pair<String, Int>? = null
    private val names = ConcurrentHashMap<E, String>()
    private var serial = 0
    @Volatile private var previewSurface: S? = null

    /** False after the shared EGL setup failed: the rig goes on with the YUV path (and says so). */
    @Volatile var usable = true
        private set

    /**
     * Rig thread. The fan for a camera session at [live] (and [iso] when a take starts with the broadcast), or the
     * running one. Null when the EGL setup fails: [usable] turns false and the rig keeps YUV.
     */
    fun start(live: Triple<Int, Int, Int>, iso: Triple<Int, Int, Int>?, onFrame: (Long) -> Unit): GlFan<S>? {
        fan?.let { return it }
        if (!usable) return null
        val p = GlPlan.atStart(live, iso, memory())
        val before = memory()
        val f = factory.start(iso?.first ?: live.first, iso?.second ?: live.second, p.pools) { why -> log("gl setup failed: $why") }
        if (f == null) { usable = false; log("gl path off: the shared EGL setup failed; YUV path"); return null }
        log(GlPlan.allocLine("start", p, before, memory()))
        f.onFrame = onFrame
        pools = p; fan = f
        isoPool = p.isoPool?.let { it to p.isoDepth }
        previewSurface?.let { addPreview(f, it) }
        return f
    }

    private fun livePool(): String = pools?.livePool ?: SlotPool.LIVE

    /** A live encoder's stream; false when the pool cannot take it or it has no input surface (the caller drops it). */
    fun attachEncoder(e: E, surface: S?, w: Int, h: Int, fps: Int): Boolean {
        val f = fan ?: return false
        if (surface == null) return false
        val name = synchronized(this) { "live${serial++}" }
        names[e] = name
        val ok = f.addStream(name, livePool(), 1, surface, w, h, fps) { releaseCodec(e) }
        if (!ok) { names.remove(e); log("gl stream $name refused (pool ${livePool()} full)") }
        return ok
    }

    /** Any thread: the encoder's stream ends first (its EGL surface destroyed on its own thread), then the codec. */
    fun releaseEncoder(e: E) {
        val name = names.remove(e)
        val f = fan
        releaser.execute {
            // removeStream runs onReleased (the codec release) once the render thread has ended; a stream that never
            // ran has no thread, and the codec is released here.
            if (name == null || f == null || !f.removeStream(name)) releaseCodec(e)
        }
    }

    /**
     * The ISO's stream: unpaced, each frame at its sensor time. [done] gets true once it is drawn into. With no pool
     * for it yet, its own is allocated off the ingest thread first; live goes on meanwhile.
     */
    fun attachIso(surface: S, iso: Triple<Int, Int, Int>, done: (Boolean) -> Unit) {
        val f = fan ?: return done(false)
        val ready = isoPool
        if (ready != null) { done(f.addStream(ISO, ready.first, ready.second, surface, iso.first, iso.second, null) {}); return }
        val before = memory()
        val (pool, p) = GlPlan.later(iso, before)
        f.addPool(pool) { ok ->
            log(GlPlan.allocLine(if (ok) "iso_added" else "iso_add_failed", p, before, memory()))
            if (!ok) { done(false); return@addPool }
            isoPool = pool.name to p.isoDepth
            done(f.addStream(ISO, pool.name, p.isoDepth, surface, iso.first, iso.second, null) {})
        }
    }

    /**
     * Blocking (call off the rig thread): the ISO's stream ends before its encoder is told the input ended. A pool
     * added for it alone goes with it (live's pool is untouched); the start pool is kept for the next take.
     */
    fun detachIso(f: GlFan<S>? = fan) {
        f ?: return
        f.removeStream(ISO)
        if (isoPool?.first == SlotPool.ISO && pools?.isoPool != SlotPool.ISO) { f.removePool(SlotPool.ISO); isoPool = null }
    }

    /** The screen's preview surface came or went. Going: blocks until its render thread let go of it. */
    fun preview(surface: S?) {
        if (surface === previewSurface) return
        val f = fan
        if (previewSurface != null) f?.removeStream(PREVIEW)
        previewSurface = surface
        if (surface != null && f != null) addPreview(f, surface)
    }

    private fun addPreview(f: GlFan<S>, s: S) {
        if (!f.addStream(PREVIEW, livePool(), 1, s, PREVIEW_W, PREVIEW_H, null) {}) log("gl preview refused (pool ${livePool()} full)")
    }

    /** One line of counters: each stream's shown, repeats, superseded, queue drops and stall. */
    fun stats(stallOf: (E) -> Long?): String {
        val f = fan ?: return "gl off"
        val enc = names.entries.map { (e, n) -> GlPlan.streamWords(n, f.paceCounts(n), f.counts(n), f.maxDrawMs(n), stallOf(e)) }
        val iso = f.counts(ISO)?.let { GlPlan.streamWords(ISO, f.paceCounts(ISO), it, f.maxDrawMs(ISO), null) }
        val skips = listOfNotNull(pools?.livePool, isoPool?.first).distinct().joinToString(",") { "${it}_ingest_skips=${f.ingestSkips(it) ?: 0}" }
        return (enc + listOfNotNull(iso) + skips).joinToString(" ")
    }

    /** Rig thread, at the end of video: every stream ends on its own thread, then ingest and the shared context. */
    fun release() {
        val f = fan ?: return
        fan = null; pools = null; isoPool = null
        val left = names.keys.toList(); names.clear()
        releaser.execute { f.release(); left.forEach(releaseCodec) }
    }

    companion object {
        const val ISO = "iso"
        const val PREVIEW = "preview"
        /** The live screen's TextureView buffer (LiveActivity sets 1280x720). */
        const val PREVIEW_W = 1280
        const val PREVIEW_H = 720
    }
}
