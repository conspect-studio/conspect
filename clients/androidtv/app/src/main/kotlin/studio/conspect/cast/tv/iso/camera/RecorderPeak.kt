package studio.conspect.cast.tv.iso.camera

/** Single worker writer; UI can only see the most recent aggregate, never PCM or history. */
internal class RecorderPeak(private val optedIn: Boolean) {
    private class Sample(val at: Long, val value: Int)
    @Volatile private var sample: Sample? = null
    private var running = false
    private var primed = false

    fun start() { running = optedIn }

    fun poll(now: Long, permitted: Boolean, read: () -> Int) {
        if (!running || !permitted) return stop()
        val value = try {
            read()
        } catch (_: RuntimeException) {
            primed = false
            sample = null
            return
        }
        // getMaxAmplitude returns a synthetic zero on its first invocation.
        sample = if (!primed || value < 0) null else Sample(now, value)
        primed = true
    }

    fun latest(now: Long): Int? = sample?.takeIf { now - it.at in 0..1000L }?.value

    fun stop() {
        running = false
        primed = false
        sample = null
    }
}
