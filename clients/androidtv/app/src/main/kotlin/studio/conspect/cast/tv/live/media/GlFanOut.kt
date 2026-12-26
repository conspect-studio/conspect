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
 * The GL side of the camera fan-out (lead, #1070 GL outline A, corrections 1, 4, 7, 8). It is not wired into
 * LiveRig yet: the rig keeps its present path until the device runs prove this one.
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
class GlFanOut private constructor(
    private val display: EGLDisplay,
    private val config: EGLConfig,
    private val root: EGLContext,
    private val pbuffer: EGLSurface,
    private val thread: HandlerThread,
    private val handler: Handler,
    val width: Int,
    val height: Int,
    slots: Int,
) {
    private val queues = FrameQueues(slots)
    private val fan = FanOut(queues)
    private val textures = IntArray(slots)
    private val fbos = IntArray(slots)
    /** Each slot's last write fence, deleted when ingest takes the slot again (every reader has waited on it). */
    private val writeFences = LongArray(slots)
    private var oesTex = 0
    private var ingestProg = 0
    private var surfaceTexture: SurfaceTexture? = null
    private val texMatrix = FloatArray(16)
    private var frameNo = 0L
    @Volatile private var released = false

    /** The camera's output Surface (the ingest SurfaceTexture), made on the ingest thread. */
    var cameraSurface: Surface? = null
        private set

    companion object {
        private const val EGL_RECORDABLE_ANDROID = 0x3142

        /** Null when any part of the shared EGL setup fails: the present path stays (correction 7). */
        fun start(width: Int, height: Int, slots: Int, onError: (String) -> Unit = {}): GlFanOut? {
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
            val g = GlFanOut(display, config, root, pbuffer, thread, Handler(thread.looper), width, height, slots)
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
        GLES20.glGenTextures(textures.size, textures, 0)
        GLES20.glGenFramebuffers(fbos.size, fbos, 0)
        for (i in textures.indices) {
            GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, textures[i])
            GLES20.glTexImage2D(GLES20.GL_TEXTURE_2D, 0, GLES20.GL_RGBA, width, height, 0, GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, null)
            GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR)
            GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR)
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, fbos[i])
            GLES20.glFramebufferTexture2D(GLES20.GL_FRAMEBUFFER, GLES20.GL_COLOR_ATTACHMENT0, GLES20.GL_TEXTURE_2D, textures[i], 0)
            check(GLES20.glCheckFramebufferStatus(GLES20.GL_FRAMEBUFFER) == GLES20.GL_FRAMEBUFFER_COMPLETE) { "fbo" }
        }
        GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, 0)
        check(GLES20.glGetError() == GLES20.GL_NO_ERROR) { "slot memory" }
        ingestProg = program(VS, FS_OES)
        val st = SurfaceTexture(oesTex).apply { setDefaultBufferSize(width, height) }
        st.setOnFrameAvailableListener({ ingest() }, handler)
        surfaceTexture = st
        cameraSurface = Surface(st)
    }

    /** The camera delivered a frame (on the ingest thread). Never waits on a consumer. */
    private fun ingest() {
        val st = surfaceTexture ?: return
        if (released) return
        st.updateTexImage()
        st.getTransformMatrix(texMatrix)
        val ns = st.timestamp
        fan.frame(frameNo++, ns, { slot, readFences ->
            readFences.forEach(::waitOn)                          // correction 1: no rewrite while a reader reads
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, fbos[slot])
            GLES20.glViewport(0, 0, width, height)
            quad(ingestProg, GLES11Ext.GL_TEXTURE_EXTERNAL_OES, oesTex, texMatrix)
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, 0)
            readFences.forEach { (it as? Long)?.let(GLES30::glDeleteSync) }
            if (writeFences[slot] != 0L) GLES30.glDeleteSync(writeFences[slot])
            fence().also { writeFences[slot] = it }
        })
    }

    /**
     * A consumer: an encoder's input Surface (or the preview's) at w x h. [onReleased] runs after its thread has
     * destroyed its EGL surface; only then may the caller release the codec. False when the pool cannot cover it or
     * its EGL surface cannot be made: the caller keeps the present path for it.
     */
    fun addStream(name: String, depth: Int, surface: Surface, w: Int, h: Int, onReleased: () -> Unit = {}): Boolean {
        var ctx: EGLContext = EGL14.EGL_NO_CONTEXT
        var egl: EGLSurface = EGL14.EGL_NO_SURFACE
        var prog = 0
        var ready = false
        val added = fan.add(name, depth, { e ->
            if (!ready) {
                ctx = EGL14.eglCreateContext(display, config, root, intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 3, EGL14.EGL_NONE), 0)
                egl = EGL14.eglCreateWindowSurface(display, config, surface, intArrayOf(EGL14.EGL_NONE), 0)
                check(ctx != EGL14.EGL_NO_CONTEXT && egl != EGL14.EGL_NO_SURFACE && EGL14.eglMakeCurrent(display, egl, egl, ctx)) { "stream EGL" }
                prog = program(VS, FS_2D); ready = true
            }
            waitOn(e.written)
            GLES20.glViewport(0, 0, w, h)
            quad(prog, GLES20.GL_TEXTURE_2D, textures[e.slot], IDENTITY)
            EGLExt.eglPresentationTimeANDROID(display, egl, e.sensorNs)
            val read = fence()
            EGL14.eglSwapBuffers(display, egl)
            read
        }, onThreadEnd = {
            if (egl != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(display, egl)
            EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
            if (ctx != EGL14.EGL_NO_CONTEXT) EGL14.eglDestroyContext(display, ctx)
            EGL14.eglReleaseThread()
            onReleased()
        })
        return added
    }

    /** The preview surface went, or an encoder is being replaced: its thread ends; the others go on. */
    fun removeStream(name: String) = fan.remove(name)

    fun ingestSkips(): Long = queues.ingestSkips()
    fun counts(name: String): FrameQueues.Counts? = queues.counts(name)

    /** Streams first (each tears down on its own thread), then ingest, then the root context. */
    fun release() {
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
