package studio.conspect.cast.tv.link

import android.app.Application
import android.content.Intent
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import studio.conspect.cast.tv.live.service.LiveIntent
import studio.conspect.cast.tv.live.service.LiveIntentStore
import studio.conspect.cast.tv.live.service.LiveService
import studio.conspect.cast.tv.live.ui.LiveActivity

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35])
class OfflineEntryTest {
    private fun buttons(view: View): List<Button> = when (view) {
        is Button -> listOf(view)
        is ViewGroup -> (0 until view.childCount).flatMap { buttons(view.getChildAt(it)) }
        else -> emptyList()
    }

    @Test fun untrustedLauncherExtrasNeverStartOrConfigureCapture() {
        val activity = Robolectric.buildActivity(ShellActivity::class.java,
            Intent().putExtra("record", true).putExtra("microphone", true)).setup().get()
        val shell = shadowOf(activity)
        assertNull(shell.nextStartedActivity)
        // Exactly two entries on a phone: the offline ISO and the connected flow's sign-in (#1070). Neither starts
        // anything until tapped (asserted above); the ISO one is checked here.
        val all = buttons(activity.findViewById(android.R.id.content))
        assertEquals(listOf("Sign in to go live", "Record ISO offline").sorted(), all.map { it.text.toString() }.sorted())
        val entry = all.single { it.text.toString() == "Record ISO offline" }
        assertTrue(entry.performClick())
        val setup = requireNotNull(shell.nextStartedActivity)
        assertEquals("studio.conspect.cast.tv.iso.ui.IsoActivity", setup.component?.className)
        assertNull(setup.extras)
        assertNull(setup.data)
        assertNull(shell.nextStartedActivity)
    }

    @Test fun resumeWithoutNewIntentOffersExplicitReturnOnlyWhileRunning() {
        val controller = Robolectric.buildActivity(ShellActivity::class.java).setup()
        val activity = controller.get()
        val shell = shadowOf(activity)
        fun entry() = buttons(activity.findViewById(android.R.id.content)).singleOrNull { it.text == "Return to broadcast" }
        assertNull(entry())
        try {
            controller.pause().stop()
            LiveService.activeIntent = LiveIntent("engine", "object", true, false, false, false, 42L, destination = "Studio")
            LiveService.activeBroadcast = true
            controller.restart().start().resume()
            assertNull(shell.nextStartedActivity)
            assertTrue(requireNotNull(entry()).performClick())
            val target = requireNotNull(shell.nextStartedActivity)
            assertEquals(LiveActivity::class.java.name, target.component?.className)
            assertEquals("engine", target.getStringExtra(LiveActivity.EXTRA_ENGINE))
            assertEquals("object", target.getStringExtra(LiveActivity.EXTRA_OBJECT))
            assertEquals("Studio", target.getStringExtra(LiveActivity.EXTRA_DESTINATION))
            assertFalse(target.hasExtra(LiveActivity.EXTRA_SIGN_IN))
            assertNull(shell.nextStartedService)
            controller.pause().stop().restart().start().resume()
            assertNull(shell.nextStartedActivity)
            val stale = requireNotNull(entry())
            LiveService.activeBroadcast = false
            stale.performClick()
            assertNull(shell.nextStartedActivity)
            assertNull(entry())
        } finally {
            LiveService.activeBroadcast = false
            controller.pause().stop().destroy()
        }
    }

    @Test fun recreatedShellDoesNotAutomaticallyOpenExistingBroadcast() {
        val previousBroadcast = LiveService.activeBroadcast
        val previousIntent = LiveService.activeIntent
        try {
            LiveService.activeIntent = LiveIntent("engine", "object", true, false, false, false, 42L)
            LiveService.activeBroadcast = true
            val restored = Robolectric.buildActivity(ShellActivity::class.java).create(android.os.Bundle())
            try {
                assertNull(shadowOf(restored.get()).nextStartedActivity)
                assertTrue(restored.get().openExistingBroadcast())
                assertEquals(LiveActivity::class.java.name, shadowOf(restored.get()).nextStartedActivity.component?.className)
            } finally {
                restored.destroy()
            }
        } finally {
            LiveService.activeBroadcast = previousBroadcast
            LiveService.activeIntent = previousIntent
        }
    }

    @Test fun tvHasNoRecordingEntry() {
        val activity = Robolectric.buildActivity(ShellActivity::class.java).setup().get()
        val screen = ShellScreen(activity, FormFactor.TV, false, {}) {}
        screen.render(LinkState(), false)
        assertTrue(buttons(screen.root).isEmpty())
    }

    @Test fun interruptedIsoOnlyTapOpensPreviewWithoutStartingCapture() {
        val app = org.robolectric.RuntimeEnvironment.getApplication()
        val intentFile = LiveService.intentFile(app)
        val outcomeFile = LiveService.outcomeFile(app)
        val original = if (intentFile.exists()) intentFile.readBytes() else null
        val originalOutcome = if (outcomeFile.exists()) outcomeFile.readBytes() else null
        val stoppedIso = LiveIntent("engine", "object", true, true, true, false, 42L, aliveAtMs = 42L,
            sending = false, sent = true)
        try {
            LiveIntentStore(intentFile).save(stoppedIso)
            // RESUME opens preview only; late-tap bookkeeping may start the service but cannot start capture.
            val notification = studio.conspect.cast.tv.live.service.LiveNotifications.interrupted(app, isoOnly = true)
            requireNotNull(notification.contentIntent).send()
            val systemOpened = requireNotNull(shadowOf(app).nextStartedActivity)
            assertEquals(ShellActivity::class.java.name, systemOpened.component?.className)
            assertEquals(LiveService.ACTION_RESUME_TAP, systemOpened.action)
            val reopened = Robolectric.buildActivity(ShellActivity::class.java, systemOpened).setup().get()
            val shell = shadowOf(reopened)
            val opened = requireNotNull(shell.nextStartedActivity)
            assertEquals(LiveActivity::class.java.name, opened.component?.className)
            assertTrue(opened.getBooleanExtra(LiveActivity.EXTRA_INTERRUPTED, false))
            val bookkeeping = requireNotNull(shell.nextStartedService)
            assertEquals(LiveService.ACTION_LATE_TAP, bookkeeping.action)
            assertFalse(bookkeeping.action == LiveService.ACTION_START)
            assertFalse(bookkeeping.action == LiveService.ACTION_RESUME_TAP)
            val outcome = studio.conspect.cast.tv.live.service.OutcomeStore(outcomeFile).peek()
            assertTrue(requireNotNull(outcome).isoOnlyAtInterruption)
            assertEquals("Recording interrupted just now · may be incomplete · not live now",
                studio.conspect.cast.tv.live.service.OutcomeNote.text(outcome, 42L))
        } finally {
            if (original == null) intentFile.delete() else intentFile.writeBytes(original)
            if (originalOutcome == null) outcomeFile.delete() else outcomeFile.writeBytes(originalOutcome)
        }
    }
}
