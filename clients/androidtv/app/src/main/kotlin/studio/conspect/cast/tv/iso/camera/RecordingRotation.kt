package studio.conspect.cast.tv.iso.camera

/** Clockwise MP4 hint for an unmirrored file. Surface rotation is in quarter turns, not degrees. */
internal fun recordingRotation(sensorDegrees: Int, displayRotation: Int, front: Boolean): Int {
    require(sensorDegrees in 0..270 && sensorDegrees % 90 == 0 && displayRotation in 0..3)
    val degrees = displayRotation * 90
    return (sensorDegrees + (if (front) degrees else -degrees) + 360) % 360
}
