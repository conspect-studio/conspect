package studio.conspect.cast.tv.live.ui

/** Same-instance gate handoff. The caller serializes these transitions with camera ownership. */
internal class PreviewReattach {
    private var ownsGate = false
    private var wanted = false

    fun deferIfOwned(): Boolean {
        wanted = ownsGate
        return ownsGate
    }

    fun acquired() { ownsGate = true }
    fun cancel() { wanted = false }

    fun released(): Boolean {
        ownsGate = false
        return wanted
    }

    fun takeReady(): Boolean {
        if (ownsGate || !wanted) return false
        wanted = false
        return true
    }
}
