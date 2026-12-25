package studio.conspect.cast.tv.live.media

import studio.conspect.cast.tv.iso.IsoCapacity

/**
 * The high-resolution ISO's format (#1070, design approved by lead): chosen once per device from what the camera, the
 * encoders and the session guarantee, shown to the person as it really is. Pure: the inputs are the device's lists.
 */
internal data class IsoFormat(val width: Int, val height: Int, val fps: Int, val hevc: Boolean, val videoBps: Int, val audioBps: Int = AUDIO_BPS) {
    val bitsPerSecond: Long get() = videoBps.toLong() + audioBps
    /** "4K HEVC · 45 Mb/s" as on the screen. */
    val label: String get() = "${name(height)} ${if (hevc) "HEVC" else "H.264"} · ${mbps(videoBps)} Mb/s"

    companion object {
        const val AUDIO_BPS = 256_000

        /** Candidates, best first: 2160p30, 1080p30, 720p30 (720p is the last resort). */
        val LADDER = listOf(3840 to 2160, 1920 to 1080, 1280 to 720)

        /** Board rates (lead): 2160p30 HEVC 45, AVC 60; 1080p30 HEVC 16, AVC 20; 720p30 8 Mb/s. */
        fun boardRate(height: Int, hevc: Boolean): Int = when {
            height >= 2160 -> if (hevc) 45_000_000 else 60_000_000
            height >= 1080 -> if (hevc) 16_000_000 else 20_000_000
            else -> 8_000_000
        }

        fun name(height: Int) = when { height >= 2160 -> "4K"; height >= 1080 -> "1080p"; else -> "${height}p" }
        fun mbps(bps: Int): String = if (bps % 1_000_000 == 0) "${bps / 1_000_000}" else String.format(java.util.Locale.ROOT, "%.1f", bps / 1e6)

        /**
         * The best candidate every check accepts:
         * - [cameraSizes]: PRIVATE/SurfaceTexture output sizes with a min frame duration that allows 30 fps.
         * - [sessionOk]: the device accepts that session (isSessionConfigurationSupported on API 28+, else the guaranteed
         *   tables), with the live encoder's surface alongside.
         * - [encoder]: for (hevc, w, h, fps): the encoder's maximum bitrate, or null if it cannot encode that at 30 fps
         *   while the live encoder also runs (performance points, max instances >= 2, the dual-encoder trial).
         * HEVC first where the hardware does it. A bitrate above the encoder's range uses its maximum, shown truly.
         */
        fun choose(
            cameraSizes: Set<Pair<Int, Int>>,
            sessionOk: (Int, Int) -> Boolean,
            encoder: (hevc: Boolean, w: Int, h: Int, fps: Int) -> Int?,
            fps: Int = 30,
        ): IsoFormat? {
            for ((w, h) in LADDER) {
                if ((w to h) !in cameraSizes || !sessionOk(w, h)) continue
                for (hevc in listOf(true, false)) {
                    val max = encoder(hevc, w, h, fps) ?: continue
                    return IsoFormat(w, h, fps, hevc, minOf(boardRate(h, hevc), max))
                }
            }
            return null
        }

        /** Free time at this format after the rate-scaled reserve, as "2 h 10 min" (whole minutes). */
        fun freeTime(freeBytes: Long, f: IsoFormat): String {
            val s = IsoCapacity.secondsLeftAt(freeBytes, f.bitsPerSecond)
            val h = s / 3600; val m = (s % 3600) / 60
            return if (h > 0) "$h h $m min" else "$m min"
        }
    }
}
