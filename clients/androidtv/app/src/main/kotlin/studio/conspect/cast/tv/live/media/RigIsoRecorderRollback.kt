package studio.conspect.cast.tv.live.media

/** Construction steps of [RigIsoRecorder], observable so a test can fail any one of them. */
internal interface RigIsoRecorderHooks {
    fun acquired(name: String) {}
    fun released(name: String) {}
    /** On the file thread, before the writer is opened. */
    fun openingFile() {}
}

/** What a constructor has taken so far, given back newest first if it does not finish. Single-threaded. */
internal class RigIsoRecorderRollback(private val hooks: RigIsoRecorderHooks) {
    private val held = ArrayList<Pair<String, () -> Unit>>()

    /** Registers before reporting, so a failure from here on also releases [resource]. */
    fun <T> own(name: String, resource: T, release: (T) -> Unit): T {
        held.add(name to { release(resource) })
        hooks.acquired(name)
        return resource
    }

    /** Releases everything; a release that throws is kept on [cause] and the rest still run. */
    fun unwind(cause: Throwable) {
        while (held.isNotEmpty()) {
            val (name, release) = held.removeAt(held.lastIndex)
            try {
                release()
                hooks.released(name)
            } catch (e: Throwable) {
                if (e !== cause) cause.addSuppressed(e)
            }
        }
    }
}
