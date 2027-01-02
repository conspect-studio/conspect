package studio.conspect.cast.tv.live.service

import android.app.Application
import android.app.Notification
import org.junit.Assert.assertFalse
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/**
 * Run 51904479070: the ISO_STALLED alert had no string mapping and killed the live process. Every alert and every
 * ongoing state is built here with the real resources, private and public, so a missing mapping fails in CI.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [24, 25, 35], application = Application::class)
class LiveNotificationsBuildTest {
    private val ctx get() = RuntimeEnvironment.getApplication()

    @Test fun capacityAlertNeverPromisesSaveBeforeClose() {
        for (terminal in listOf(false, true)) {
            val n = LiveNotifications.isoFailed(ctx, LiveEffect.IsoFailure("space", terminal, storageFull = true))
            assertEquals(if (terminal) "Recording stopped: storage full" else "Recording stopped: storage full · live continues",
                n.extras.getCharSequence(Notification.EXTRA_TITLE).toString())
            assertEquals(if (terminal) "Check the take. Live was already stopped." else "Check the take. Live continues.",
                n.extras.getCharSequence(Notification.EXTRA_TEXT).toString())
        }
    }

    private fun allFacts(): List<OffScreenFacts> {
        val out = ArrayList<OffScreenFacts>()
        for (s in Sending.entries) for (cam in listOf(true, false)) for (mic in listOf(true, false)) for (muted in listOf(true, false))
            for (call in listOf(true, false)) for (iso in listOf(true, false)) for (gap in listOf(0L, 240L)) for (low in listOf(true, false))
                out += OffScreenFacts(s, cam, mic, true, muted, call, iso, gap, low)
        return out
    }

    private fun texts(n: Notification) = listOf(n.extras.getCharSequence(Notification.EXTRA_TITLE), n.extras.getCharSequence(Notification.EXTRA_TEXT))

    @Test @Config(sdk = [24]) fun api24KeepsIsoFailureAndFallbackPriorityHigh() {
        assertEquals(Notification.PRIORITY_HIGH, LiveNotifications.isoFailed(ctx, "space").priority)
        assertEquals(Notification.PRIORITY_HIGH, LiveNotifications.fallbackEvent(ctx).priority)
    }

    @Test @Config(sdk = [25]) fun api25KeepsIsoFailureAndFallbackPriorityHigh() {
        assertEquals(Notification.PRIORITY_HIGH, LiveNotifications.isoFailed(ctx, "space").priority)
        assertEquals(Notification.PRIORITY_HIGH, LiveNotifications.fallbackEvent(ctx).priority)
    }

    @Test fun everyAlertAndEveryOngoingStateBuildsWithItsStrings() {
        for (f in allFacts()) for (dest in listOf("Studio A", null)) {
            val s = LiveSummary(f, live = true, destination = dest, stopPrompt = null, sinceWallMs = 0, startedAtMs = 0)
            for (e in OffScreenEvent.entries) {
                val n = LiveNotifications.event(ctx, e, s)
                for (t in texts(n) + texts(n.publicVersion)) assertFalse("$e $f", t.isNullOrBlank())
                for (t in texts(n.publicVersion)) assertFalse("$e public names the engine", t.toString().contains("Studio A"))
            }
            val n = LiveNotifications.live(ctx, s)
            for (t in texts(n) + texts(n.publicVersion)) assertFalse("ongoing $f", t.isNullOrBlank())
        }
    }

    @Test fun onlyTheStorageAlertSpeaksOfSpace() {
        val space = Regex("space|storage|not saving|disk", RegexOption.IGNORE_CASE)
        for (t in listOf(Text.LIVE_ALERT_ISO_NO_PICTURE, Text.LIVE_ALERT_ISO_NO_PICTURE_TEXT, Text.LIVE_TEXT_ISO_NO_PICTURE)) {
            val s = ctx.getString(LiveNotifications.res(t, false))
            assertFalse(s, space.containsMatchIn(s))
        }
        assertFalse(space.containsMatchIn(IsoStall.CAMERA.problem))
        assertTrue(ctx.getString(LiveNotifications.res(Text.LIVE_ALERT_ISO_STALLED_TEXT, false)).contains("free space"))
    }

    @Test fun everyTextHasAResourceThatResolves() {
        for (t in Text.entries) for (public in listOf(true, false))
            assertTrue(t.name, ctx.getString(LiveNotifications.res(t, public)).isNotBlank())
    }

    @Test fun theFallbackAlertBuilds() {
        assertFalse(texts(LiveNotifications.fallbackEvent(ctx)).any { it.isNullOrBlank() })
        val recording = texts(LiveNotifications.fallbackEvent(ctx, live = false)).last().toString()
        assertTrue(recording, recording.contains("recording") && !recording.contains("broadcasting"))
    }

    @Test fun isoFailureNotificationNamesOnlyTheRecordingFailureAndReason() {
        val n = LiveNotifications.isoFailed(ctx, "Camera unavailable")
        assertTrue(texts(n).first().toString().contains("ISO recording failed"))
        assertTrue(texts(n).last().toString().contains("Camera unavailable"))
        assertFalse(texts(n).first().toString().contains("Not live"))
    }

    @Test fun isoOnlyInterruptionUsesRecordingCopyAndBuildsWithoutResumeIntent() {
        val n = LiveNotifications.interrupted(ctx, isoOnly = true)
        assertTrue(texts(n).first().toString().contains("Recording interrupted"))
        assertTrue(texts(n).last().toString().contains("recording may be incomplete"))
        assertTrue(n.contentIntent.toString().isNotBlank())
        val live = LiveNotifications.interrupted(ctx)
        assertTrue(texts(live).first().toString().contains("Broadcast interrupted"))
    }
}
