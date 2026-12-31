package studio.conspect.cast.tv.live.ui

import android.content.Intent
import android.view.View
import android.view.ViewGroup
import android.widget.TextView
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import studio.conspect.cast.tv.live.service.LiveIntent
import studio.conspect.cast.tv.live.service.LiveService

/** #1081: the live screen's state and controls are the running broadcast's, so its studio name must be too. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class StudioIdentityTest {
    @Before fun setUp() {
        LiveService.activeRig = null
        LiveService.activeBroadcast = false
    }

    @After fun tearDown() {
        LiveService.activeRig = null
        LiveService.activeBroadcast = false
    }

    private fun running(engine: String, source: String) {
        LiveService.activeIntent = LiveIntent(engine, source, true, true, false, false, 42L, destination = "Studio A")
        LiveService.activeBroadcast = true
    }

    private fun screenForB() = Robolectric.buildActivity(LiveActivity::class.java,
        Intent(RuntimeEnvironment.getApplication(), LiveActivity::class.java)
            .putExtra(LiveActivity.EXTRA_ENGINE, "engine-b")
            .putExtra(LiveActivity.EXTRA_OBJECT, "cam-1")
            .putExtra(LiveActivity.EXTRA_DESTINATION, "Studio B"))

    private fun texts(v: View): List<String> = when (v) {
        is TextView -> listOf(v.text.toString())
        is ViewGroup -> (0 until v.childCount).flatMap { texts(v.getChildAt(it)) }
        else -> emptyList()
    }

    private fun studios(a: LiveActivity) =
        texts(a.findViewById(android.R.id.content)).filter { it == "Studio A" || it == "Studio B" }

    @Test fun aRunningBroadcastIsNeverShownUnderAnotherStudiosName() {
        running("engine-a", "cam-1") // the same source id on another engine is another source
        val screen = screenForB().setup()
        assertEquals(listOf("Studio A"), studios(screen.get()))

        // A ended: the screen returns to the studio the person connected to.
        LiveService.activeBroadcast = false
        screen.pause().resume()
        assertEquals(listOf("Studio B"), studios(screen.get()))
    }

    @Test fun anOpenScreenTakesTheRunningStudiosName() {
        val screen = screenForB().setup()
        assertEquals(listOf("Studio B"), studios(screen.get()))

        running("engine-a", "cam-1")
        screen.pause().resume()
        assertEquals(listOf("Studio A"), studios(screen.get()))
    }
}
