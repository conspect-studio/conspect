package studio.conspect.cast.tv.live.media

import android.graphics.SurfaceTexture
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES11Ext
import android.opengl.GLES20
import android.opengl.GLES30
import android.os.Handler
import android.os.HandlerThread
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * The GL side of the camera fan-out (lead, #1070 GL outline A, corrections 1, 4, 7, 8). LiveRig uses it only when
 * asked (glPath); the YUV path stays the default until this one passes the emulator legs.
 *
 * - Ingest thread (the share root): the camera writes into one SurfaceTexture (OES). Per frame, ingest waits on
 *   the slot's read fences (glWaitSync, GPU side), draws the OES frame with its transform into the slot's RGBA
 *   texture, leaves a write fence, and publishes. The shader samples and writes RGB as it is, full range: with a
 *   surface input the ENCODER converts RGB to YUV by its KEY_COLOR_* tags, so the range is applied once, there
 *   (correction 4; the colour-bars test decides).
 * - One render thread per stream, with its own EGL context shared with ingest. Its window is the encoder's input
 *   Surface or the preview's. Per frame it waits on the write fence (GPU side), draws the slot scaled to its size,
 *   stamps eglPresentationTimeANDROID from the sensor time, swaps, and leaves its read fence.
 * - EGL config: RGBA8888, ES 3, EGL_RECORDABLE_ANDROID (correction 7). [start] returns null when the display,
 *   config, shared context or a pbuffer cannot be made; the caller keeps the present path and says so.
 * - The preview is a stream like the others: [removeStream] when its surface goes (home, recents, rotation, screen
 *   off), and ingest and both encoders go on (correction 8).
 * - Teardown order per stream: the render thread ends, its EGL surface and context are destroyed on that thread, and
 *   only then is the caller told it may release the codec ([addStream]'s onReleased).
 */
internal class GlFanOut private constructor(
    private val display: EGLDisplay,
    private val config: EGLConfig,
    private val root: EGLContext,
    private val pbuffer: EGLSurface,
    private val thread: HandlerThread,
    private val handler: Handler,
    /** The camera's output size for this session (the ingest SurfaceTexture's buffers). */
    val width: Int,
    val height: Int,
    spec: List<SlotPool>,
) : GlFan<Surface> {
    private class Pool(val spec: SlotPool) {
        val queues = FrameQueues(spec.slots)
        val textures = IntArray(spec.slots)
        val fbos = IntArray(spec.slots)
        /** Each slot's last write fence, deleted when ingest takes the slot again (every reader has waited on it). */
        val writeFences = LongArray(spec.slots)
    }

    private val pools = java.util.concurrent.ConcurrentHashMap(spec.associate { it.name to Pool(it) })
    private val fan = FanOut(pools.mapValues { it.value.queues })
    private var oesTex = 0
    private var ingestProg = 0
    private var surfaceTexture: SurfaceTexture? = null
    private val texMatrix = FloatArray(16)
    private var frameNo = 0L
    @Volatile private var released = false

    /** Ingest thread, per camera frame with its sensor time (the rig ends a camera switch on the first one). */
    @Volatile override var onFrame: ((Long) -> Unit)? = null

    /** A camera (after a switch) delivers at another size: the ingest buffers follow; the pools stay. */
    override fun cameraSize(w: Int, h: Int) { handler.post { surfaceTexture?.setDefaultBufferSize(w, h) } }

    /** The camera's output Surface (the ingest SurfaceTexture), made on the ingest thread. */
    override var cameraSurface: Surface? = null
        private set

    companion object {
        private const val EGL_RECORDABLE_ANDROID = 0x3142

        /** Null when any part of the shared EGL setup fails: the present path stays (correction 7). */
        /**
         * At the camera's session size [cameraW] x [cameraH], with the pools needed before any frame (the live-size
         * pool, or an ISO plan's pools when the take starts with the broadcast). Their slots are allocated and
         * touched on the ingest thread before the first frame. An ISO started later comes in with [addPool].
         */
        fun start(cameraW: Int, cameraH: Int, pools: List<SlotPool>, onError: (String) -> Unit = {}): GlFanOut? {
            val display = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
            val v = IntArray(2)
            if (display == EGL14.EGL_NO_DISPLAY || !EGL14.eglInitialize(display, v, 0, v, 1)) { onError("no EGL display"); return null }
            val attrs = intArrayOf(
                EGL14.EGL_RED_SIZE, 8, EGL14.EGL_GREEN_SIZE, 8, EGL14.EGL_BLUE_SIZE, 8, EGL14.EGL_ALPHA_SIZE, 8,
                EGL14.EGL_RENDERABLE_TYPE, EGLExt.EGL_OPENGL_ES3_BIT_KHR,
                EGL14.EGL_SURFACE_TYPE, EGL14.EGL_WINDOW_BIT or EGL14.EGL_PBUFFER_BIT,
                EGL_RECORDABLE_ANDROID, 1, EGL14.EGL_NONE,
            )
            val configs = arrayOfNulls<EGLConfig>(1); val n = IntArray(1)
            if (!EGL14.eglChooseConfig(display, attrs, 0, configs, 0, 1, n, 0) || n[0] == 0) { onError("no recordable EGL config"); return null }
            val config = configs[0]!!
            val ctxAttrs = intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 3, EGL14.EGL_NONE)
            val root = EGL14.eglCreateContext(display, config, EGL14.EGL_NO_CONTEXT, ctxAttrs, 0)
            if (root == EGL14.EGL_NO_CONTEXT) { onError("no EGL context"); return null }
            val pbuffer = EGL14.eglCreatePbufferSurface(display, config, intArrayOf(EGL14.EGL_WIDTH, 1, EGL14.EGL_HEIGHT, 1, EGL14.EGL_NONE), 0)
            if (pbuffer == EGL14.EGL_NO_SURFACE) { EGL14.eglDestroyContext(display, root); onError("no pbuffer"); return null }
            val thread = HandlerThread("fanout-ingest").apply { start() }
            val g = GlFanOut(display, config, root, pbuffer, thread, Handler(thread.looper), cameraW, cameraH, pools)
            val ok = java.util.concurrent.CountDownLatch(1); var good = false
            g.handler.post { good = runCatching { g.setUp() }.isSuccess; ok.countDown() }
            if (!ok.await(2, java.util.concurrent.TimeUnit.SECONDS) || !good) { g.release(); onError("ingest GL setup failed"); return null }
            return g
        }

        private const val VS = """#version 300 es
in vec2 pos; uniform mat4 tm; out vec2 uv;
void main() { gl_Position = vec4(pos, 0.0, 1.0); uv = (tm * vec4((pos + 1.0) * 0.5, 0.0, 1.0)).xy; }"""
        // Full range in and out: no range step here (correction 4).
        private const val FS_OES = """#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
precision mediump float; uniform samplerExternalOES tex; in vec2 uv; out vec4 c;
void main() { c = vec4(texture(tex, uv).rgb, 1.0); }"""
        private const val FS_2D = """#version 300 es
precision mediump float; uniform sampler2D tex; in vec2 uv; out vec4 c;
void main() { c = vec4(texture(tex, uv).rgb, 1.0); }"""
        private val IDENTITY = FloatArray(16).also { android.opengl.Matrix.setIdentityM(it, 0) }
        private val QUAD = ByteBuffer.allocateDirect(8 * 4).order(ByteOrder.nativeOrder()).asFloatBuffer()
            .put(floatArrayOf(-1f, -1f, 1f, -1f, -1f, 1f, 1f, 1f)).also { it.position(0) }

        private fun program(vs: String, fs: String): Int {
            fun shader(type: Int, src: String) = GLES20.glCreateShader(type).also {
                GLES20.glShaderSource(it, src); GLES20.glCompileShader(it)
                val ok = IntArray(1); GLES20.glGetShaderiv(it, GLES20.GL_COMPILE_STATUS, ok, 0)
                check(ok[0] != 0) { "shader" }
            }
            return GLES20.glCreateProgram().also {
                GLES20.glAttachShader(it, shader(GLES20.GL_VERTEX_SHADER, vs))
                GLES20.glAttachShader(it, shader(GLES20.GL_FRAGMENT_SHADER, fs))
                GLES20.glBindAttribLocation(it, 0, "pos")
                GLES20.glLinkProgram(it)
                val ok = IntArray(1); GLES20.glGetProgramiv(it, GLES20.GL_LINK_STATUS, ok, 0)
                check(ok[0] != 0) { "link" }
            }
        }

        private fun quad(prog: Int, target: Int, tex: Int, tm: FloatArray) {
            GLES20.glUseProgram(prog)
            GLES20.glActiveTexture(GLES20.GL_TEXTURE0); GLES20.glBindTexture(target, tex)
            GLES20.glUniform1i(GLES20.glGetUniformLocation(prog, "tex"), 0)
            GLES20.glUniformMatrix4fv(GLES20.glGetUniformLocation(prog, "tm"), 1, false, tm, 0)
            GLES20.glEnableVertexAttribArray(0)
            GLES20.glVertexAttribPointer(0, 2, GLES20.GL_FLOAT, false, 0, QUAD)
            GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
        }

        private fun fence(): Long = GLES30.glFenceSync(GLES30.GL_SYNC_GPU_COMMANDS_COMPLETE, 0).also { GLES20.glFlush() }

        private fun waitOn(f: Any?) {
            val s = f as? Long ?: return
            GLES30.glWaitSync(s, 0, GLES30.GL_TIMEOUT_IGNORED)
        }
    }

    private fun setUp() {
        check(EGL14.eglMakeCurrent(display, pbuffer, pbuffer, root))
        val t = IntArray(1); GLES20.glGenTextures(1, t, 0); oesTex = t[0]
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, oesTex)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
        for (p in pools.values) { allocateTextures(p); attach(p) }
        // Lead: every slot is touched once (cleared) and the GPU waits for it, so the memory is really backed now,
        // before the first frame, and a failure shows here rather than later.
        GLES20.glFinish()
        check(GLES20.glGetError() == GLES20.GL_NO_ERROR) { "slot memory" }
        ingestProg = program(VS, FS_OES)
        val st = SurfaceTexture(oesTex).apply { setDefaultBufferSize(width, height) }
        st.setOnFrameAvailableListener({ ingest() }, handler)
        surfaceTexture = st
        cameraSurface = Surface(st)
    }

    /** Textures for [p] in the current context, each cleared once through a temporary framebuffer. */
    private fun allocateTextures(p: Pool) {
        val textures = p.textures; val w = p.spec.w; val h = p.spec.h
        GLES20.glGenTextures(textures.size, textures, 0)
        val tmp = IntArray(1); GLES20.glGenFramebuffers(1, tmp, 0)
        GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, tmp[0])
        for (i in textures.indices) {
            GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, textures[i])
            GLES20.glTexImage2D(GLES20.GL_TEXTURE_2D, 0, GLES20.GL_RGBA, w, h, 0, GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, null)
            GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
            GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
            GLES20.glFramebufferTexture2D(GLES20.GL_FRAMEBUFFER, GLES20.GL_COLOR_ATTACHMENT0, GLES20.GL_TEXTURE_2D, textures[i], 0)
            check(GLES20.glCheckFramebufferStatus(GLES20.GL_FRAMEBUFFER) == GLES20.GL_FRAMEBUFFER_COMPLETE) { "fbo" }
            GLES20.glViewport(0, 0, w, h)
            GLES20.glClearColor(0f, 0f, 0f, 1f); GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT)
        }
        GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, 0)
        GLES20.glDeleteFramebuffers(1, tmp, 0)
    }

    /** Ingest's own framebuffers for [p]'s textures (framebuffers are not shared between contexts). Cheap. */
    private fun attach(p: Pool) {
        GLES20.glGenFramebuffers(p.fbos.size, p.fbos, 0)
        for (i in p.fbos.indices) {
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, p.fbos[i])
            GLES20.glFramebufferTexture2D(GLES20.GL_FRAMEBUFFER, GLES20.GL_COLOR_ATTACHMENT0, GLES20.GL_TEXTURE_2D, p.textures[i], 0)
            check(GLES20.glCheckFramebufferStatus(GLES20.GL_FRAMEBUFFER) == GLES20.GL_FRAMEBUFFER_COMPLETE) { "fbo" }
        }
        GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, 0)
    }

    /**
     * Lead: an ISO started while live is on the air. Its pool is allocated and touched on a separate thread with its
     * own shared context (clear + glFinish there), never on ingest or a render thread, so live does not stall. Then
     * ingest only makes its framebuffers for it and starts filling it. [done] gets false when the memory could not
     * be had; the take then steps down and live is untouched. The camera must already deliver at least the pool's
     * size ([width] x [height]): a larger ISO than the session's camera size needs the session reconfigured first.
     */
    override fun addPool(pool: SlotPool, done: (Boolean) -> Unit) {
        if (pools.containsKey(pool.name)) { done(false); return }
        Thread({
            val p = Pool(pool)
            val ctx = EGL14.eglCreateContext(display, config, root, intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 3, EGL14.EGL_NONE), 0)
            val pb = EGL14.eglCreatePbufferSurface(display, config, intArrayOf(EGL14.EGL_WIDTH, 1, EGL14.EGL_HEIGHT, 1, EGL14.EGL_NONE), 0)
            val ok = ctx != EGL14.EGL_NO_CONTEXT && pb != EGL14.EGL_NO_SURFACE && EGL14.eglMakeCurrent(display, pb, pb, ctx) &&
                runCatching { allocateTextures(p); GLES20.glFinish(); GLES20.glGetError() == GLES20.GL_NO_ERROR }.getOrDefault(false)
            if (!ok && p.textures[0] != 0) GLES20.glDeleteTextures(p.textures.size, p.textures, 0)
            EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
            if (pb != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(display, pb)
            if (ctx != EGL14.EGL_NO_CONTEXT) EGL14.eglDestroyContext(display, ctx)
            EGL14.eglReleaseThread()
            if (!ok || released) { done(false); return@Thread }
            handler.post {
                val attached = runCatching { attach(p) }.isSuccess && fan.addPool(pool.name, p.queues)
                if (attached) pools[pool.name] = p
                done(attached)
            }
        }, "fanout-alloc").apply { isDaemon = true; start() }
    }

    /** After its streams are removed: ingest stops filling it, and its framebuffers and textures go. */
    override fun removePool(name: String) { handler.post {
        val p = pools.remove(name) ?: return@post
        fan.removePool(name)
        GLES20.glDeleteFramebuffers(p.fbos.size, p.fbos, 0)
        GLES20.glDeleteTextures(p.textures.size, p.textures, 0)
        p.writeFences.filter { it != 0L }.forEach(GLES30::glDeleteSync)
    } }

    /** The camera delivered a frame (on the ingest thread). Never waits on a consumer. */
    private fun ingest() {
        val st = surfaceTexture ?: return
        if (released) return
        st.updateTexImage()
        st.getTransformMatrix(texMatrix)
        // The buffer as the ImageReader gave it: crop and V flip only, never the turn or a front camera's mirror
        // (the turn goes in the catalog; the sent picture is never mirrored).
        val tm = CameraTransform.raw(texMatrix)
        val ns = st.timestamp
        onFrame?.invoke(ns)
        fan.frame(frameNo++, ns, { pool, slot, readFences ->
            val p = pools.getValue(pool)
            readFences.forEach(::waitOn)                          // correction 1: no rewrite while a reader reads
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, p.fbos[slot])
            GLES20.glViewport(0, 0, p.spec.w, p.spec.h)
            quad(ingestProg, GLES11Ext.GL_TEXTURE_EXTERNAL_OES, oesTex, tm)
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, 0)
            readFences.forEach { (it as? Long)?.let(GLES30::glDeleteSync) }
            if (p.writeFences[slot] != 0L) GLES30.glDeleteSync(p.writeFences[slot])
            fence().also { p.writeFences[slot] = it }
        })
    }

    /**
     * A consumer: an encoder's input Surface (or the preview's) at w x h. [onReleased] runs after its thread has
     * destroyed its EGL surface; only then may the caller release the codec. False when the pool cannot cover it or
     * its EGL surface cannot be made: the caller keeps the present path for it.
     */
    override fun addStream(name: String, pool: String, depth: Int, surface: Surface, w: Int, h: Int, fps: Int?,
                           onReleased: () -> Unit): Boolean {
        val textures = pools[pool]?.textures ?: return false
        var ctx: EGLContext = EGL14.EGL_NO_CONTEXT
        var egl: EGLSurface = EGL14.EGL_NO_SURFACE
        var prog = 0
        var ready = false
        var lastRead = 0L
        var lastFrame: FrameQueues.Entry? = null
        val added = fan.add(name, depth, { e, ptsNs ->
            if (!ready) {
                ctx = EGL14.eglCreateContext(display, config, root, intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 3, EGL14.EGL_NONE), 0)
                egl = EGL14.eglCreateWindowSurface(display, config, surface, intArrayOf(EGL14.EGL_NONE), 0)
                check(ctx != EGL14.EGL_NO_CONTEXT && egl != EGL14.EGL_NO_SURFACE && EGL14.eglMakeCurrent(display, egl, egl, ctx)) { "stream EGL" }
                prog = program(VS, FS_2D); ready = true
            }
            waitOn(e.written)
            GLES20.glViewport(0, 0, w, h)
            quad(prog, GLES20.GL_TEXTURE_2D, textures[e.slot], IDENTITY)
            EGLExt.eglPresentationTimeANDROID(display, egl, ptsNs)
            // A repeat redraws the held frame: its newer read fence replaces the older one, which was never handed
            // on, so it goes here. A new frame's fence is never deleted here: the old one went to the pool with its
            // slot, and ingest deletes it after waiting on it.
            if (lastFrame === e && lastRead != 0L) GLES30.glDeleteSync(lastRead)
            val read = fence(); lastRead = read; lastFrame = e
            EGL14.eglSwapBuffers(display, egl)
            read
        }, onThreadEnd = {
            if (egl != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(display, egl)
            EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
            if (ctx != EGL14.EGL_NO_CONTEXT) EGL14.eglDestroyContext(display, ctx)
            EGL14.eglReleaseThread()
            onReleased()
        }, pool = pool, pacer = fps?.let { FramePacer(it) })
        return added
    }

    /** The preview surface went, or an encoder is being replaced: its thread ends; the others go on. */
    override fun removeStream(name: String): Boolean = fan.remove(name)

    override fun ingestSkips(pool: String): Long? = pools[pool]?.queues?.ingestSkips()
    override fun counts(name: String): FrameQueues.Counts? = pools.values.firstNotNullOfOrNull { it.queues.counts(name) }
    override fun maxDrawMs(name: String): Long? = fan.maxDrawMs(name)
    override fun paceCounts(name: String): Triple<Long, Long, Long>? = fan.paceCounts(name)

    /** Streams first (each tears down on its own thread), then ingest, then the root context. */
    override fun release() {
        if (released) return
        released = true
        fan.stopAll()
        val done = java.util.concurrent.CountDownLatch(1)
        handler.post {
            runCatching {
                surfaceTexture?.setOnFrameAvailableListener(null)
                cameraSurface?.release(); surfaceTexture?.release()
                EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
                EGL14.eglDestroySurface(display, pbuffer)
                EGL14.eglDestroyContext(display, root)
                EGL14.eglReleaseThread()
            }
            done.countDown()
        }
        done.await(2, java.util.concurrent.TimeUnit.SECONDS)
        thread.quitSafely()
    }
}
