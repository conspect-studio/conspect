package studio.conspect.cast.tv.iso

import android.os.ParcelFileDescriptor.AutoCloseInputStream
import android.os.SystemClock
import android.view.accessibility.AccessibilityNodeInfo
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.security.MessageDigest
import java.util.Locale

/** Only reachable through the synthetic-ci-avd guard. Read Downloads as the AVD shell,
 * never by giving the target app additional permissions. No shell output in test results. */
internal class IsoDocumentPicker(id: String, source: File) {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val ui = instrumentation.uiAutomation
    private val name = "Conspect-${id.take(8).uppercase(Locale.ROOT)}.mp4"
    private val path = "/sdcard/Download/$name"
    private val size = source.length()
    private val expected = digest(source)

    init {
        require(name.matches(Regex("Conspect-[0-9A-F]{8}\\.mp4")))
        require(size in 1..32L * 1024 * 1024)
        requireNoCopy()
    }

    private fun digest(file: File): ByteArray {
        val hash = MessageDigest.getInstance("SHA-256")
        file.inputStream().use { input ->
            val buffer = ByteArray(16384)
            while (true) {
                val count = input.read(buffer)
                if (count == -1) break
                hash.update(buffer, 0, count)
            }
        }
        return hash.digest()
    }

    private fun AccessibilityNodeInfo.nodes(): Sequence<AccessibilityNodeInfo> = sequence {
        yield(this@nodes)
        for (index in 0 until childCount) getChild(index)?.let { yieldAll(it.nodes()) }
    }

    private fun button(): AccessibilityNodeInfo {
        val deadline = SystemClock.elapsedRealtime() + 20_000
        while (SystemClock.elapsedRealtime() < deadline) {
            val root = ui.rootInActiveWindow
            if (root != null && root.packageName?.toString() in setOf("com.google.android.documentsui", "com.android.documentsui")) {
                val nodes = root.nodes().filter { it.isVisibleToUser }.toList()
                val save = nodes.singleOrNull {
                    it.isClickable && it.isEnabled && it.text?.toString()?.equals("Save", ignoreCase = true) == true
                }
                if (save != null && nodes.any { it.isEditable && it.text?.toString() == name } &&
                    nodes.any { it.text?.toString() == "Downloads" }) return save
            }
            SystemClock.sleep(150)
        }
        error("Expected Downloads create-document window not ready")
    }

    fun cancel() {
        button()
        check(ui.performGlobalAction(android.accessibilityservice.AccessibilityService.GLOBAL_ACTION_BACK))
        // The first Back may only dismiss the input method.
        val deadline = SystemClock.elapsedRealtime() + 2500
        while (SystemClock.elapsedRealtime() < deadline) {
            if (ui.rootInActiveWindow?.packageName == instrumentation.targetContext.packageName) return
            SystemClock.sleep(100)
        }
        button()
        check(ui.performGlobalAction(android.accessibilityservice.AccessibilityService.GLOBAL_ACTION_BACK))
    }

    fun save() = check(button().performAction(AccessibilityNodeInfo.ACTION_CLICK))

    private fun shell(command: String) = AutoCloseInputStream(ui.executeShellCommand(command))
    fun requireNoCopy() {
        // UiAutomation executes an argv, not a shell expression. Inspect only the disposable
        // AVD's Download directory. Never log entries or accept a name collision.
        val directory = shell("ls -d /sdcard/Download").bufferedReader().use { it.readLine() }
        check(directory == "/sdcard/Download")
        val entries = shell("ls -1 /sdcard/Download").bufferedReader().use { it.readLines() }
        check(entries.none { it.equals(name, ignoreCase = true) })
    }

    fun readVerifiedCopy(): File {
        val copy = File.createTempFile("picker-", ".mp4", instrumentation.targetContext.noBackupFilesDir)
        try {
            shell("cat $path").use { input ->
                copy.outputStream().use { output ->
                    val buffer = ByteArray(16384)
                    var total = 0L
                    while (true) {
                        val count = input.read(buffer)
                        if (count == -1) break
                        total += count
                        check(total <= size)
                        output.write(buffer, 0, count)
                    }
                    check(total == size)
                }
            }
            check(expected.contentEquals(digest(copy)))
            return copy
        } catch (failure: Throwable) {
            copy.delete()
            throw failure
        }
    }

}
