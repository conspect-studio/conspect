package studio.conspect.cast.tv.iso.ui

import android.Manifest.permission.CAMERA
import android.app.Application
import android.content.Intent
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.view.TextureView
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Switch
import android.widget.TextView
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowCameraCharacteristics

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w390dp-h840dp-port")
class IsoActivityTest {
    private fun View.tree(): Sequence<View> = sequence {
        yield(this@tree)
        if (this@tree is ViewGroup) for (i in 0 until childCount) yieldAll(getChildAt(i).tree())
    }
    private fun IsoActivity.all() = window.decorView.tree()
    private fun IsoActivity.label(value: String) = all().filterIsInstance<TextView>().first { it.text.toString() == value }

    @Test @Config(qualifiers = "w1280dp-h800dp-land-xhdpi")
    fun tabletSetupCentersHeaderSwitchAndPinnedAction() = checkSetupColumn(1280, 520)

    @Test fun phoneSetupKeepsOriginalGutters() = checkSetupColumn(390, 350)

    private fun checkSetupColumn(windowDp: Int, controlDp: Int) {
        val lifecycle = Robolectric.buildActivity(IsoActivity::class.java).setup()
        val activity = lifecycle.get()
        val density = activity.resources.displayMetrics.density
        val root = activity.findViewById<ViewGroup>(android.R.id.content)!!
        val width = (windowDp * density).toInt()
        val height = (800 * density).toInt()
        root.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
        root.layout(0, 0, width, height)
        fun View.leftEdge() = IntArray(2).also { getLocationInWindow(it) }[0] -
            IntArray(2).also { root.getLocationInWindow(it) }[0]
        val toggle = activity.all().filterIsInstance<Switch>().single()
        val action = activity.label("Allow camera access")
        assertEquals((controlDp * density).toInt(), toggle.width)
        assertEquals((width - toggle.width) / 2, toggle.leftEdge())
        assertEquals(toggle.leftEdge(), activity.label("Conspect").leftEdge())
        assertEquals(toggle.leftEdge() + toggle.width, activity.label("Recordings").let { it.leftEdge() + it.width })
        assertEquals(toggle.leftEdge(), action.leftEdge())
        assertEquals(toggle.width, action.width)
        lifecycle.pause().stop().destroy()
    }

    @Test fun setupStartsPrivateAndPermissionDoesNotActivateCamera() {
        val intent = Intent().putExtra("start", true).putExtra("microphone", true)
        val lifecycle = Robolectric.buildActivity(IsoActivity::class.java, intent).setup()
        val activity = lifecycle.get()
        assertFalse(activity.label("Share").isEnabled)
        assertFalse(activity.label("Both").isEnabled)
        assertFalse(activity.all().filterIsInstance<Switch>().single().isChecked)
        assertTrue(activity.all().none { it is TextureView })
        shadowOf(activity.application).grantPermissions(CAMERA)
        activity.onRequestPermissionsResult(860, arrayOf(CAMERA), intArrayOf(PERMISSION_GRANTED))
        activity.label("Preview camera")
        assertTrue(activity.all().none { it is TextureView })
        lifecycle.pause().resume()
        assertTrue(activity.all().none { it is TextureView })
        lifecycle.pause().stop().destroy()
    }

    @Test fun explicitPreviewIsSecureAndCannotResumeAfterPause() {
        val lifecycle = Robolectric.buildActivity(IsoActivity::class.java).create()
        val activity = lifecycle.get()
        val info = ShadowCameraCharacteristics.newCameraCharacteristics()
        shadowOf(info).set(CameraCharacteristics.LENS_FACING, CameraCharacteristics.LENS_FACING_BACK)
        shadowOf(info).set(CameraCharacteristics.SENSOR_ORIENTATION, 90)
        shadowOf(activity.getSystemService(CameraManager::class.java)!!).addCamera("0", info)
        shadowOf(activity.application).grantPermissions(CAMERA)
        lifecycle.start().resume().visible().windowFocusChanged(true)
        assertTrue(activity.all().none { it is TextureView })
        activity.label("Preview camera").performClick()
        assertTrue(activity.all().any { it is TextureView })
        assertTrue(activity.window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE != 0)
        lifecycle.pause().resume()
        assertTrue(activity.all().none { it is TextureView })
        lifecycle.pause().stop().destroy()
    }

    @Test fun opensOnlyExplicitLocalLibrary() {
        val lifecycle = Robolectric.buildActivity(IsoActivity::class.java).setup()
        val activity = lifecycle.get()
        activity.label("Recordings").performClick()
        val target = shadowOf(activity).nextStartedActivity.component!!
        assertEquals(activity.packageName, target.packageName)
        assertEquals("studio.conspect.cast.tv.iso.library.IsoLibraryActivity", target.className)
        lifecycle.pause().stop().destroy()
    }
}
