package studio.conspect.cast.tv.iso

/** Estimate only. The encoder can vary its rate and other applications can consume space. */
internal object IsoCapacity {
    const val VIDEO_BITS = 5_000_000
    const val AUDIO_BITS = 128_000
    const val RESERVE = 64L * 1024 * 1024
    const val HEADROOM = 8L * 1024 * 1024
    const val STOP_AT = RESERVE + HEADROOM

    fun secondsLeft(freeBytes: Long, microphone: Boolean): Long {
        if (freeBytes <= STOP_AT) return 0
        val bitsPerSecond = VIDEO_BITS + if (microphone) AUDIO_BITS else 0
        // Allow 10% for rate variation and MP4 overhead; never multiply the volume size.
        val budgetPerSecond = (bitsPerSecond * 11L + 79) / 80
        return (freeBytes - STOP_AT) / budgetPerSecond
    }
}
