package studio.conspect.cast.tv.live.service

import android.app.Application
import android.app.Notification
import android.app.NotificationManager
import android.content.Intent
import android.os.SystemClock
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric.buildService
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowSystemClock
import java.time.Duration

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
@LooperMode(LooperMode.Mode.PAUSED)
class LiveStopPromptTest {
    private val broadcast = LiveIntent("eng", "src", camera = true, mic = false, iso = false,
        returnOn = false, startedAtMs = 100, sent = true)

    @Test fun replacedAndCancelledPromptsCannotStopLive() {
        val life = buildService(LiveService::class.java).create()
        val service = life.get()
        service.state().on(LiveEvent.UserStart(broadcast, 0))
        fun send(intent: Intent) = service.onStartCommand(intent, 0, 1)
        fun confirmation() = service.getSystemService(NotificationManager::class.java)!!.activeNotifications
            .single { it.id == LiveNotifications.ID_LIVE }.notification.actions.first().actionIntent
        try {
            fun ask() = send(LiveNotifications.stopAskIntent(service, broadcast.startedAtMs))
            send(LiveNotifications.stopAskIntent(service, broadcast.startedAtMs + 1))
            assertFalse(service.state().confirmingStop)
            ask()
            val old = confirmation()
            val oldIntent = shadowOf(old).savedIntent
            ask()
            val current = confirmation()
            assertNotEquals(old, current)
            val currentIntent = shadowOf(current).savedIntent
            send(oldIntent)
            send(Intent(oldIntent).setAction(LiveService.ACTION_STOP_CANCEL))
            assertTrue(service.state().confirmingStop)
            send(Intent(currentIntent).setAction(LiveService.ACTION_STOP_CANCEL))
            send(currentIntent)
            assertFalse(service.state().confirmingStop)
            assertTrue(service.state().mode is LiveMode.Running)
            ask()
            send(shadowOf(confirmation()).savedIntent)
            assertEquals(LiveMode.Ended(Outcome.STOPPED_BY_YOU), service.state().mode)
        } finally {
            service.stopAll()
            life.destroy()
        }
    }

    @Test fun duplicateStartKeepsNotificationStopBoundToRunningBroadcast() {
        val life = buildService(LiveService::class.java).create()
        val service = life.get()
        val previousFactory = LiveService.rigFactory
        service.state().on(LiveEvent.UserStart(broadcast, 0))
        val original = service.state().mode as LiveMode.Running
        shadowOf(service.application).grantPermissions(android.Manifest.permission.CAMERA)
        LiveService.rigFactory = { _, _, _ -> error("duplicate start must not open media") }
        val duplicate = Intent(service, LiveService::class.java).setAction(LiveService.ACTION_START)
            .putExtra(LiveService.EXTRA_INTENT, broadcast.copy(startedAtMs = broadcast.startedAtMs + 1).toJson())
        val manager = service.getSystemService(NotificationManager::class.java)!!
        fun posted() = manager.activeNotifications.single { it.id == LiveNotifications.ID_LIVE }.notification
        fun Notification.action(name: String): Intent = actions.map { shadowOf(it.actionIntent).savedIntent }
            .single { it.action == name }
        try {
            service.onStartCommand(duplicate, 0, 1)
            assertEquals(original, service.state().mode)
            val ask = shadowOf(service).lastForegroundNotification.action(LiveService.ACTION_STOP_ASK)
            service.onStartCommand(ask, 0, 2)
            assertTrue(service.state().confirmingStop)
            val confirmation = posted().action(LiveService.ACTION_STOP_CONFIRMED)

            service.onStartCommand(duplicate, 0, 3)
            val renewed = shadowOf(service).lastForegroundNotification
            assertEquals(confirmation.data, renewed.action(LiveService.ACTION_STOP_CONFIRMED).data)
            assertEquals(confirmation.data, renewed.action(LiveService.ACTION_STOP_CANCEL).data)
            service.onStartCommand(renewed.action(LiveService.ACTION_STOP_CONFIRMED), 0, 4)
            assertEquals(LiveMode.Ended(Outcome.STOPPED_BY_YOU), service.state().mode)
        } finally {
            LiveService.rigFactory = previousFactory
            service.stopAll()
            life.destroy()
        }
    }

    @Test fun deadlineRejectsDeliveryBeforeDelayedUiTimerRuns() {
        val life = buildService(LiveService::class.java).create()
        val service = life.get()
        service.state().on(LiveEvent.UserStart(broadcast, 0))
        try {
            service.onStartCommand(LiveNotifications.stopAskIntent(service, broadcast.startedAtMs), 0, 1)
            val action = service.getSystemService(NotificationManager::class.java)!!.activeNotifications
                .single { it.id == LiveNotifications.ID_LIVE }.notification.actions.first().actionIntent
            ShadowSystemClock.advanceBy(Duration.ofMillis(StopPrompt.WINDOW_MS))
            service.onStartCommand(shadowOf(action).savedIntent, 0, 2)
            assertTrue(service.state().mode is LiveMode.Running)
        } finally {
            service.stopAll()
            life.destroy()
        }
    }

    @Test fun freshServiceOnlyStopsThePersistedBroadcastForTheCurrentUnexpiredPrompt() {
        val life = buildService(LiveService::class.java).create()
        val service = life.get()
        val store = LiveIntentStore(LiveService.intentFile(service))
        val promptStore = StopPromptStore(LiveService.stopPromptFile(service))
        val current = StopPrompt.create(broadcast.startedAtMs, SystemClock.elapsedRealtime())
        try {
            promptStore.save(current)
            val other = broadcast.copy(startedAtMs = broadcast.startedAtMs + 1)
            store.save(other)
            val confirm = LiveNotifications.stopPromptIntent(service, LiveService.ACTION_STOP_CONFIRMED, current)
            service.onStartCommand(confirm, 0, 1)
            assertEquals(other, store.load())
            val isoOnly = broadcast.copy(iso = true, sending = false)
            store.save(isoOnly)
            service.onStartCommand(confirm, 0, 2)
            assertEquals(isoOnly, store.load())
            store.save(broadcast)
            service.onStartCommand(Intent(confirm).setData(null), 0, 2)
            assertEquals(broadcast, store.load())
            service.onStartCommand(confirm, 0, 3)
            assertNull(store.load())
            assertEquals(LiveMode.Ended(Outcome.STOPPED_BY_YOU), service.state().mode)
            assertNull(promptStore.load())
        } finally {
            store.clear()
            promptStore.clear()
            life.destroy()
        }
    }
}
