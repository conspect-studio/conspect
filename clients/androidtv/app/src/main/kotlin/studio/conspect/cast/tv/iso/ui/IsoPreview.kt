package studio.conspect.cast.tv.iso.ui

import android.content.Context
import android.graphics.Matrix
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.view.Surface
import android.view.TextureView
import kotlin.math.min

internal data class Lens(val id: String, val name: String, val orientation: Int, val front: Boolean)

/** Characteristics only; opening a device is exclusively the backend's job after consent. */
internal fun availableLenses(context: Context): List<Lens> {
    val manager = context.getSystemService(CameraManager::class.java) ?: return emptyList()
    return runCatching { manager.cameraIdList }.getOrNull().orEmpty().mapNotNull { id ->
        val info = runCatching { manager.getCameraCharacteristics(id) }.getOrNull() ?: return@mapNotNull null
        val facing = info[CameraCharacteristics.LENS_FACING]
        val name = when (facing) {
            CameraCharacteristics.LENS_FACING_BACK -> "Rear"
            CameraCharacteristics.LENS_FACING_FRONT -> "Front"
            else -> "External"
        }
        Lens(id, name, info[CameraCharacteristics.SENSOR_ORIENTATION] ?: return@mapNotNull null,
            facing == CameraCharacteristics.LENS_FACING_FRONT)
    }.sortedBy { it.front }.let { lenses ->
        lenses.map { lens ->
            if (lenses.count { it.name == lens.name } == 1) lens else lens.copy(name = "${lens.name} ${lens.id}")
        }
    }
}

/** Remains mounted across Preview -> Start -> Stop. Delay texture release until Camera2 closes. */
internal class IsoPreview(
    context: Context,
    private val lens: Lens,
    private val ready: (Surface) -> Unit,
    private val lost: () -> Unit,
) : TextureView(context), TextureView.SurfaceTextureListener {
    private var retired = false
    private var detached: SurfaceTexture? = null
    var output: Surface? = null
        private set

    init {
        surfaceTextureListener = this
        contentDescription = "${lens.name} camera preview"
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val width = MeasureSpec.getSize(widthMeasureSpec)
        setMeasuredDimension(width, width * 9 / 16)
    }

    override fun onSurfaceTextureAvailable(texture: SurfaceTexture, width: Int, height: Int) {
        if (retired || output != null) return
        texture.setDefaultBufferSize(1280, 720)
        transform(width, height)
        val surface = Surface(texture)
        output = surface
        ready(surface)
    }

    override fun onSurfaceTextureSizeChanged(texture: SurfaceTexture, width: Int, height: Int) = transform(width, height)
    override fun onSurfaceTextureUpdated(texture: SurfaceTexture) = Unit
    override fun onSurfaceTextureDestroyed(texture: SurfaceTexture): Boolean {
        if (retired || output == null) return true
        detached = texture
        lost()
        return false
    }

    fun retire() {
        retired = true
        output?.release()
        output = null
        detached?.release()
        detached = null
    }

    private fun transform(w: Int, h: Int) {
        if (w == 0 || h == 0) return
        // TextureView applies the sensor transform. Undo display rotation, then fit without cropping.
        val turn = (display?.rotation ?: Surface.ROTATION_0) * 90
        val swap = (lens.orientation + turn) % 180 != 0
        val width = if (swap) 720f else 1280f
        val height = if (swap) 1280f else 720f
        val scale = min(w / width, h / height)
        val quarter = turn % 180 != 0
        setTransform(Matrix().apply {
            setRotate(-turn.toFloat(), w / 2f, h / 2f)
            postScale(width * scale / (if (quarter) h else w), height * scale / (if (quarter) w else h), w / 2f, h / 2f)
        })
    }
}
