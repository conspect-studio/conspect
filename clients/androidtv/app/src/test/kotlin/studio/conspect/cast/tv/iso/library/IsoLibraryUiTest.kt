package studio.conspect.cast.tv.iso.library

import android.app.Activity
import android.app.Application
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.Looper
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.ScrollView
import android.widget.TextView
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.util.ReflectionHelpers
import studio.conspect.cast.tv.R
import studio.conspect.cast.tv.iso.IsoController
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.iso.store.IsoClipStore.Status
import java.io.ByteArrayOutputStream
import java.util.ArrayDeque
import java.util.concurrent.Executor

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class IsoLibraryUiTest {
    @get:Rule val temp = TemporaryFolder()

    private fun View.tree(): Sequence<View> = sequence {
        yield(this@tree)
        if (this@tree is ViewGroup) for (i in 0 until childCount) yieldAll(getChildAt(i).tree())
    }

    private fun withPage(page: LibraryPage, check: (IsoLibraryActivity, View) -> Unit) {
        // Recreate while the picker owns focus to avoid starting real disk work in this layout test.
        val state = Bundle().apply { putString("picker", "pending") }
        Robolectric.buildActivity(IsoLibraryActivity::class.java).create(state).start().resume().visible().use { owner ->
            val host = owner.get()
            ReflectionHelpers.setField(host, "page", page)
            ReflectionHelpers.callInstanceMethod<Unit>(host, "showList", ReflectionHelpers.ClassParameter.from(String::class.java, null))
            shadowOf(Looper.getMainLooper()).idle()
            check(host, host.findViewById(android.R.id.content))
        }
    }

    @Test fun canceledRawExportReloadsRecreatedLibrary() {
        val state = Bundle().apply { putString("picker", "pending") }
        val direct = Executor { it.run() }
        var reads = 0
        val controller = IsoController(
            openStore = { reads++; error("Test store unavailable") },
            usableBytes = { 0L }, permitted = { false }, now = { 0L },
            disk = direct, exports = { error("Unexpected export") }, main = direct, later = direct,
        ) { _, _, _ -> error("Unexpected capture") }
        Robolectric.buildActivity(IsoLibraryActivity::class.java).create(state).start().resume().visible().use { owner ->
            val host = owner.get()
            ReflectionHelpers.setField(host, "controller\$delegate", lazy { controller })
            val readsBeforeResult = reads
            val root = { host.findViewById<View>(android.R.id.content) }
            assertTrue(root().tree().filterIsInstance<TextView>().any { it.text == host.getString(R.string.iso_library_loading) })
            ReflectionHelpers.callInstanceMethod<Unit>(host, "onActivityResult",
                ReflectionHelpers.ClassParameter.from(Int::class.javaPrimitiveType, 861),
                ReflectionHelpers.ClassParameter.from(Int::class.javaPrimitiveType, Activity.RESULT_CANCELED),
                ReflectionHelpers.ClassParameter.from(Intent::class.java, null))
            assertEquals(readsBeforeResult + 1, reads)
            assertTrue(root().tree().filterIsInstance<TextView>().any { it.text == host.getString(R.string.iso_library_error) })
        }
    }

    /** Returns from the picker and leaves the export lane stalled while the rig reserves. */
    private fun pickerResult(request: Int, store: IsoClipStore, id: String, snapshot: Bundle?, out: ByteArrayOutputStream,
        check: (finish: () -> Unit, opens: () -> Int) -> Unit) {
        val jobs = ArrayDeque<Runnable>()
        val exports = ArrayDeque<Runnable>()
        val controller = IsoController(
            openStore = { store }, usableBytes = { Long.MAX_VALUE }, permitted = { false }, now = { 0L },
            disk = { jobs.add(it) }, exports = { exports.add(it) }, main = { jobs.add(it) }, later = { error("Unexpected timer") },
        ) { _, _, _ -> error("Unexpected capture") }
        fun drain() { while (jobs.isNotEmpty()) jobs.remove().run() }
        val state = Bundle().apply { putString("picker", id); putBundle("snapshot", snapshot) }
        Robolectric.buildActivity(IsoLibraryActivity::class.java).create(state).start().resume().visible().use { owner ->
            val host = owner.get()
            ReflectionHelpers.setField(host, "controller\$delegate", lazy { controller })
            val uri = Uri.parse("content://studio.conspect.test/copy.mp4")
            var opens = 0
            shadowOf(host.applicationContext.contentResolver).registerOutputStreamSupplier(uri) { opens++; out }
            ReflectionHelpers.callInstanceMethod<Unit>(host, "onActivityResult",
                ReflectionHelpers.ClassParameter.from(Int::class.javaPrimitiveType, request),
                ReflectionHelpers.ClassParameter.from(Int::class.javaPrimitiveType, Activity.RESULT_OK),
                ReflectionHelpers.ClassParameter.from(Intent::class.java, Intent().setData(uri)))
            drain()
            assertEquals(1, exports.size)
            assertEquals(0, opens)
            assertTrue(controller.busy)
            var reserved = false
            controller.reserveForRig(false) { reserved = it.isSuccess }
            drain()
            assertTrue(reserved)
            check({ exports.remove().run(); drain() }, { opens })
            assertFalse(controller.busy)
        }
    }

    @Test fun rawExportOpensItsDestinationOnlyOnTheExportLane() {
        val store = IsoClipStore(temp.root, reserveBytes = 0) { _, _ -> false }
        val take = store.reserve(false, 1)
        take.file.writeText("repair input")
        assertNull(store.publish(take.id))
        val out = ByteArrayOutputStream()
        pickerResult(861, store, take.id, null, out) { finish, opens ->
            finish()
            assertEquals(1, opens())
            assertEquals("repair input", out.toString())
        }
    }

    @Test fun verifiedExportInspectsOnTheExportLaneBeforeOpeningItsDestination() {
        val store = IsoClipStore(temp.root, reserveBytes = 0) { _, _ -> true }
        val take = store.reserve(false, 1)
        take.file.writeText("not an mp4")
        val clip = checkNotNull(store.publish(take.id))
        val snapshot = Bundle().apply {
            putString("id", clip.id); putLong("bytes", clip.bytes); putLong("modified", clip.modifiedAtMillis)
            putString("status", clip.status.name); putBoolean("microphone", false); putBoolean("audio", false)
        }
        pickerResult(860, store, clip.id, snapshot, ByteArrayOutputStream()) { finish, opens ->
            finish()
            assertEquals("the real probe rejects this file first", 0, opens())
            assertEquals(clip, store.list().single())
        }
    }

    @Test @Config(qualifiers = "w1280dp-h800dp-land-xhdpi")
    fun emptyTabletHasFullHeightRailAndBoundedAction() {
        withPage(LibraryPage(emptyList(), 0, emptyMap())) { host, root ->
            val setup = root.tree().filterIsInstance<Button>().single { it.text.toString().startsWith("Set up") }
            assertEquals("Set up a take", setup.text.toString())
            assertTrue(setup.width in 1..LibraryViews(host).dp(400))
            val rail = root.tree().filterIsInstance<ScrollView>().first()
            assertTrue(rail.height > 0)
            assertEquals(rail.height, rail.getChildAt(0).height)
        }
    }

    @Test @Config(qualifiers = "w390dp-h844dp-port-xhdpi")
    fun emptyPhoneHasFirstTakeAction() {
        withPage(LibraryPage(emptyList(), 0, emptyMap())) { _, root ->
            assertTrue(root.tree().filterIsInstance<Button>().any { it.text == "Set up a take" })
        }
    }

    @Test fun savedTakeShowsDurationOnPlayWithoutAutoStart() {
        val row = LibraryRow("01234567-test", IsoClipStore.Clip("01234567-test", 123, 1))
        val preview = Preview(java.io.File("unused"), length = "04:18")
        withPage(LibraryPage(listOf(row), 0, mapOf(row.id to preview))) { host, root ->
            assertTrue(root.tree().filterIsInstance<Button>().any { it.text == "Set up another take" })
            root.tree().single { it.tag == row.id }.performClick()
            shadowOf(Looper.getMainLooper()).idle()
            val play = root.tree().filterIsInstance<Button>().single { it.text.toString().startsWith("Play") }
            assertEquals("Play · 04:18", play.text.toString())
            assertSame(play, root.findFocus())
            assertNull(ReflectionHelpers.getField<Any?>(host, "player"))
        }
    }

    @Test fun verifiedCompleteTakeOpensPickerOnlyOnExplicitExport() {
        val row = LibraryRow("abcdefgh", IsoClipStore.Clip("abcdefgh", 10, 1, Status.COMPLETE))
        val preview = Preview(java.io.File("unused"), length = "01:23", audio = true)
        withPage(LibraryPage(listOf(row), 0, mapOf(row.id to preview))) { host, root ->
            val entry = root.tree().single { it.tag == row.id }
            assertTrue(entry.contentDescription.contains("Saved"))
            entry.performClick()
            assertNull(shadowOf(host).nextStartedActivity)
            root.tree().filterIsInstance<Button>().single { it.text == "Export a copy…" }.performClick()
            assertEquals(Intent.ACTION_CREATE_DOCUMENT, shadowOf(host).nextStartedActivity.action)
        }
    }

    @Test fun nonCompleteTakesRepeatWarningBeforePickerAndCancelRestoresExport() {
        val labels = mapOf(Status.LOW_SPACE to "Low space", Status.INTERRUPTED to "Interrupted",
            Status.RECOVERED to "Recovered", Status.UNKNOWN to "Completion unknown")
        for ((status, label) in labels) {
            val row = LibraryRow("abcdefgh", IsoClipStore.Clip("abcdefgh", 10, 1, status))
            val preview = Preview(java.io.File("unused"), length = "01:23", audio = false)
            withPage(LibraryPage(listOf(row), 0, mapOf(row.id to preview))) { host, root ->
                val entry = root.tree().single { it.tag == row.id }
                assertTrue(entry.contentDescription.contains(label))
                entry.performClick()
                assertTrue(root.tree().filterIsInstance<TextView>().any { it.text == label })
                val export = root.tree().filterIsInstance<Button>().single { it.text == "Export a copy…" }
                export.performClick()
                val dialog = org.robolectric.shadows.ShadowDialog.getLatestDialog()
                assertEquals("Cancel", (dialog.currentFocus as Button).text.toString())
                val copy = dialog.window!!.decorView.tree().filterIsInstance<TextView>().map { it.text.toString() }.toList()
                assertTrue(label in copy && "Take ABCDEFGH" in copy && "Choose location…" in copy)
                assertNull(shadowOf(host).nextStartedActivity)
                dialog.cancel()
                shadowOf(Looper.getMainLooper()).idle()
                assertSame(export, root.findFocus())
                assertNull(shadowOf(host).nextStartedActivity)
                export.performClick()
                org.robolectric.shadows.ShadowDialog.getLatestDialog().window!!.decorView.tree()
                    .filterIsInstance<Button>().single { it.text == "Choose location…" }.performClick()
                assertEquals(Intent.ACTION_CREATE_DOCUMENT, shadowOf(host).nextStartedActivity.action)
            }
        }
    }

    @Test @Config(qualifiers = "w1280dp-h800dp-land-xhdpi")
    fun tabletQuarantineKeepsSelectionAndHasNoMediaControls() {
        val row = LibraryRow("bad-take", null, canExportRaw = true)
        withPage(LibraryPage(listOf(row), 0, emptyMap())) { _, root ->
            root.tree().single { it.tag == row.id }.performClick()
            assertTrue(root.tree().single { it.tag == row.id }.isSelected)
            assertTrue(root.tree().filterIsInstance<TextView>().any { it.text == "Needs repair" })
            assertFalse(root.tree().any { it is androidx.media3.ui.PlayerView })
            // Still no playback or verified-copy export; only the bytes as recorded may leave the phone (lead).
            val buttons = root.tree().filterIsInstance<Button>().map { it.text.toString() }
            assertFalse(buttons.any { it.startsWith("Play") || it == "Export a copy…" })
            assertTrue(buttons.contains("Export the file as recorded…"))
            val back = root.findFocus() as Button
            assertEquals("Back to list", back.text.toString())
            back.performClick()
            assertEquals(row.id, root.findFocus().tag)
        }
    }

    @Test fun repairMarkerWithoutSingleFileDoesNotOfferRawExport() {
        val row = LibraryRow("repair-marker", null)
        withPage(LibraryPage(listOf(row), 0, emptyMap())) { host, root ->
            root.tree().single { it.tag == row.id }.performClick()
            assertTrue(root.tree().filterIsInstance<TextView>().any { it.text == host.getString(R.string.iso_library_incomplete) })
            assertFalse(root.tree().filterIsInstance<Button>().any { it.text == host.getString(R.string.iso_library_export_raw) })
            assertTrue(root.tree().filterIsInstance<TextView>().any { it.text == host.getString(R.string.iso_library_no_export) })
        }
    }

    @Test fun documentPickerReceivesOnlySuggestedNameAndMimeNotPrivateMedia() {
        val clip = IsoClipStore.Clip("01234567-test", 123, 1)
        val intent = exportIntent(LibraryRow(clip.id, clip))
        assertEquals(Intent.ACTION_CREATE_DOCUMENT, intent.action)
        assertEquals("video/mp4", intent.type)
        assertTrue(intent.hasCategory(Intent.CATEGORY_OPENABLE))
        assertEquals("Conspect-01234567.mp4", intent.getStringExtra(Intent.EXTRA_TITLE))
        assertNull(intent.data)
        assertNull(intent.clipData)
        assertEquals(setOf(Intent.EXTRA_TITLE), intent.extras!!.keySet())
        assertThrows(IllegalArgumentException::class.java) { exportIntent(LibraryRow(clip.id, null)) }
    }

    @Test fun modalCyclesFocusAndOnlyExplicitConfirmationDeletes() {
        Robolectric.buildActivity(Activity::class.java).setup().use { owner ->
            val host = owner.get()
            val ui = LibraryViews(host)
            val source = ui.button(R.string.iso_library_delete) {}
            host.setContentView(source)
            var removed = 0
            val dialog = ui.confirm("Take 1234", source) { removed++ }
            fun focused() = (dialog.currentFocus as Button).text.toString()
            fun key(code: Int, shift: Boolean = false) {
                for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
                    dialog.dispatchKeyEvent(KeyEvent(0, 0, action, code, 0, if (shift) KeyEvent.META_SHIFT_ON else 0))
                }
            }
            assertEquals("Cancel", focused())
            key(KeyEvent.KEYCODE_TAB)
            assertEquals("Delete permanently", focused())
            key(KeyEvent.KEYCODE_TAB, shift = true)
            assertEquals("Cancel", focused())
            key(KeyEvent.KEYCODE_ESCAPE)
            shadowOf(Looper.getMainLooper()).idle()
            assertFalse(dialog.isShowing)
            assertTrue(source.hasFocus())
            assertEquals(0, removed)
            val confirm = ui.confirm("Take 1234", source) { removed++ }
            confirm.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_TAB))
            confirm.currentFocus!!.performClick()
            assertEquals(1, removed)
        }
    }
}
