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

    /**
     * Reserve and headroom scaled with the take's rate (lead: 64 MB + 8 MB is ~13 s at 45 Mb/s). The reserve keeps
     * ~15 s of the take's own rate free for the system (never below [RESERVE]); headroom is ~3 s of writing between
     * free-space checks (never below [HEADROOM]).
     */
    fun reserveFor(bitsPerSecond: Long): Long = maxOf(RESERVE, bitsPerSecond / 8 * 15)
    fun headroomFor(bitsPerSecond: Long): Long = maxOf(HEADROOM, bitsPerSecond / 8 * 3)
    fun stopAtFor(bitsPerSecond: Long): Long = reserveFor(bitsPerSecond) + headroomFor(bitsPerSecond)

    /** True when this take's filesystem has crossed the capacity safety floor for its actual encoded bitrate. */
    fun mustStop(freeBytes: Long, bitsPerSecond: Long): Boolean = freeBytes <= stopAtFor(bitsPerSecond)

    /** Seconds of a take at [bitsPerSecond] (video + audio) that fit in [freeBytes], after the scaled reserve. */
    fun secondsLeftAt(freeBytes: Long, bitsPerSecond: Long): Long {
        val stop = stopAtFor(bitsPerSecond)
        if (freeBytes <= stop || bitsPerSecond <= 0) return 0
        return (freeBytes - stop) / ((bitsPerSecond * 11 + 79) / 80)
    }
}
