package studio.conspect.cast.tv.iso.library

import android.app.Activity
import android.app.Application
import android.content.Intent
import android.os.Looper
import android.view.KeyEvent
import android.widget.Button
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import studio.conspect.cast.tv.R
import studio.conspect.cast.tv.iso.store.IsoClipStore

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class IsoLibraryUiTest {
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
