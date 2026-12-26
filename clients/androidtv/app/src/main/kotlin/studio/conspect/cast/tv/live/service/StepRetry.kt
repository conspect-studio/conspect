package studio.conspect.cast.tv.live.service

/**
 * A live size step that could not be made (lead, #1070): the working encoder stays, and the step is tried again
 * after 10 s, 30 s, then every 60 s, until it succeeds ([succeeded] starts the ladder over). Pure.
 */
internal class StepRetry(private val delaysMs: List<Long> = listOf(10_000L, 30_000L, 60_000L)) {
    private var failures = 0
    /** The wait before the next try after one more failure. */
    fun failed(): Long = delaysMs[minOf(failures, delaysMs.size - 1)].also { failures++ }
    fun succeeded() { failures = 0 }
    val attempts: Int get() = failures
}
