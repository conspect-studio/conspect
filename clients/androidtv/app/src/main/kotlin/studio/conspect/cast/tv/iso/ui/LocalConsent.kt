package studio.conspect.cast.tv.iso.ui

/** One per explicit Preview tap. Only the main thread advances it; workers can read enabled. */
internal class LocalConsent {
    private enum class Step { NEW, WAITING, OPENING, LIVE, TRANSFER, RECORD, CLOSED }
    @Volatile private var step = Step.NEW
    val enabled get() = step != Step.NEW && step != Step.CLOSED

    private fun move(from: Step, to: Step): Boolean {
        if (step != from) return false
        step = to
        return true
    }

    fun openPreview(foreground: Boolean, permitted: Boolean) =
        foreground && permitted && move(Step.NEW, Step.WAITING)
    fun surfaceReady() = move(Step.WAITING, Step.OPENING)
    fun live() = move(Step.OPENING, Step.LIVE)
    fun start(busy: Boolean = false) = !busy && move(Step.LIVE, Step.TRANSFER)
    fun handoff(foreground: Boolean, permitted: Boolean, busy: Boolean = false): Boolean {
        if (!foreground || !permitted || busy) revoke()
        return move(Step.TRANSFER, Step.RECORD)
    }
    fun revoke() { step = Step.CLOSED }
}
