package studio.conspect.cast.tv.live

import android.app.Instrumentation
import android.graphics.Bitmap
import android.os.Bundle
import java.io.File

/** Writes only to the cache directory reserved for this instrumentation invocation. */
internal class LiveReviewShots(private val instrumentation: Instrumentation, arguments: Bundle) {
    private val directory: File
    private val states = setOf(
        "iso-only-muted", "battery", "sound-lost", "sign-in-needed", "retry-stall", "interrupted-preview",
        "studio-identity", "iso-storage-failure",
    )

    init {
        val token = requireNotNull(arguments.getString("liveRun")) { "Missing Live review run token" }
        require(Regex("[0-9a-f]{32}").matches(token)) { "Invalid Live review run token" }
        val parent = File(instrumentation.targetContext.cacheDir, "live-review")
        check(parent.mkdirs() || parent.isDirectory) { "Cannot create Live review cache" }
        directory = File(parent, token)
        check(directory.mkdir()) { "Live review run directory must be new" }
    }

    /** The caller owns the bitmap and must check that the expected state is visible. */
    fun record(state: String, bitmap: Bitmap) {
        require(state in states) { "Unknown Live review state" }
        val output = File(directory, "$state.png")
        check(output.createNewFile()) { "Duplicate Live review state" }
        output.outputStream().use { check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)) }
        instrumentation.sendStatus(2, Bundle().apply { putString("live_review", state) })
    }
}
