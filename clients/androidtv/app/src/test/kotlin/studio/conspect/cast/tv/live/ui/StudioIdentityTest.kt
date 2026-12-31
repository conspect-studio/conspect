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
import studio.conspect.cast.tv.live.service.LiveController
import studio.conspect.cast.tv.live.service.LiveIntent
import studio.conspect.cast.tv.live.service.LiveMode
import studio.conspect.cast.tv.live.service.LiveService
import studio.conspect.cast.tv.live.service.Outcome
import studio.conspect.cast.tv.live.service.OutcomeRecord
import studio.conspect.cast.tv.live.service.OutcomeStore

/** #1081: the live screen's state and controls are the running broadcast's, so its studio name must be too. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class StudioIdentityTest {
    @Before fun setUp() {
        LiveService.activeRig = null
        LiveService.activeBroadcast = false
        LiveService.activeIntent = null
    }

    @After fun tearDown() {
        LiveService.activeRig = null
        LiveService.activeBroadcast = false
        LiveService.activeIntent = null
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

    @Test fun aTerminalIsoOutcomeOnANewIdleScreenUsesTheStoredOutcomeNoteText() {
        val app = RuntimeEnvironment.getApplication()
        val store = OutcomeStore(LiveService.outcomeFile(app))
        val now = System.currentTimeMillis()
        store.record(OutcomeRecord(Outcome.ISO_FAILED, now - 60_000L, now, everSent = false,
            failure = "Not enough free space for the ISO"))
        try {
            val activity = screenForB().setup().get()
            val visible = texts(activity.findViewById(android.R.id.content))
            assertEquals(true, visible.contains("ISO recording failed · Not enough free space for the ISO"))
        } finally { store.clear() }
    }

    @Test fun aTerminalIsoTransitionOnAnOpenScreenUsesThePersistedOutcomeText() {
        val activity = screenForB().setup().get()
        val store = OutcomeStore(LiveService.outcomeFile(RuntimeEnvironment.getApplication()))
        val started = System.currentTimeMillis() - 60_000L
        store.record(OutcomeRecord(Outcome.ISO_FAILED, started, System.currentTimeMillis(), everSent = false,
            failure = "Not enough free space for the ISO"))
        try {
            LiveService.activeIntent = LiveIntent("engine-b", "cam-1", camera = true, mic = true, iso = true,
                returnOn = false, startedAtMs = started)
            LiveService.activeBroadcast = true
            val listener = LiveActivity::class.java.getDeclaredField("listener").apply { isAccessible = true }
                .get(activity) as (LiveController) -> Unit
            val ended = LiveController()
            val field = LiveController::class.java.getDeclaredField("mode")
                .apply { isAccessible = true }
            field.set(ended, LiveMode.Ended(Outcome.ISO_FAILED))
            listener(ended)
            assertEquals(true, texts(activity.findViewById(android.R.id.content))
                .contains("ISO recording failed · Not enough free space for the ISO"))
        } finally {
            store.clear()
            LiveService.activeBroadcast = false
        }
    }
}
