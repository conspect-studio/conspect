package studio.conspect.cast.tv.live.media

/**
 * The camera's SurfaceTexture transform (column-major 4x4 from getTransformMatrix) carries the crop, GL's V flip,
 * and for a preview-like consumer the sensor turn and the front camera's mirror. The encoders must get what the
 * YUV ImageReader gave: the buffer as it is, un-turned and un-mirrored (the turn goes in the catalog, the receiver
 * turns; the sent picture is never mirrored). [raw] keeps only the crop and the V flip. Pure.
 */
object CameraTransform {
    /** The matrix sampling the same crop rectangle with the plain orientation (1,0,0,-1). */
    fun raw(m: FloatArray): FloatArray {
        // The images of the unit square's corners; their bounding box is the crop in texture space.
        val us = FloatArray(4); val vs = FloatArray(4)
        var i = 0
        for (x in 0..1) for (y in 0..1) {
            us[i] = m[0] * x + m[4] * y + m[12]; vs[i] = m[1] * x + m[5] * y + m[13]; i++
        }
        val u0 = us.min(); val u1 = us.max(); val v0 = vs.min(); val v1 = vs.max()
        return FloatArray(16).also {
            it[0] = u1 - u0; it[5] = -(v1 - v0); it[10] = 1f; it[15] = 1f
            it[12] = u0; it[13] = v1
        }
    }
}
