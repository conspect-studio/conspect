package studio.conspect.cast.tv.iso.library

import android.app.Activity
import android.app.Application
import android.content.Intent
import android.os.Bundle
import android.os.Looper
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.ScrollView
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.util.ReflectionHelpers
import studio.conspect.cast.tv.R
import studio.conspect.cast.tv.iso.store.IsoClipStore

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class IsoLibraryUiTest {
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
