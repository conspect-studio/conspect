package studio.conspect.cast.tv.live.service

import android.media.AudioDeviceInfo
import org.junit.Assert.*
import org.junit.Test

class ReturnRouteTest {
    @Test fun headphonesWhenConnectedElseTheSpeakerNeverTheEarpiece() {
        val speaker = listOf(AudioDeviceInfo.TYPE_BUILTIN_SPEAKER, AudioDeviceInfo.TYPE_BUILTIN_EARPIECE)
        assertEquals(ReturnOutput.SPEAKER, ReturnRoute.choose(speaker))
        assertEquals(ReturnOutput.HEADPHONES, ReturnRoute.choose(speaker + AudioDeviceInfo.TYPE_WIRED_HEADSET))
        assertEquals(ReturnOutput.HEADPHONES, ReturnRoute.choose(speaker + AudioDeviceInfo.TYPE_BLUETOOTH_SCO))
        assertEquals("the person's choice wins", ReturnOutput.SPEAKER,
            ReturnRoute.choose(speaker + AudioDeviceInfo.TYPE_WIRED_HEADSET, preferSpeaker = true))
    }

    @Test fun echoCancellationIsOnWheneverTheReturnIsOnTheSpeaker() {
        assertTrue(ReturnRoute.needsEchoCancel(ReturnOutput.SPEAKER))
        assertFalse(ReturnRoute.needsEchoCancel(ReturnOutput.HEADPHONES))
    }

    @Test fun communicationRouteRejectsTheEarpieceAndFallsBackWhenAHeadsetIsNotUsable() {
        val ear = AudioDeviceInfo.TYPE_BUILTIN_EARPIECE
        val speaker = AudioDeviceInfo.TYPE_BUILTIN_SPEAKER
        val usb = AudioDeviceInfo.TYPE_USB_HEADSET
        val tried = mutableListOf<Int>()
        assertEquals(ReturnOutput.SPEAKER, ReturnRoute.select(listOf(ear, speaker, usb), { it }) {
            tried.add(it); it == speaker
        })
        assertEquals(listOf(usb, speaker), tried)
        assertNull(ReturnRoute.select(listOf(ear), { it }) { fail("must not request the earpiece"); false })
        assertNull(ReturnRoute.select(listOf(speaker), { it }) { false })
    }

    @Test fun reapplyOnDeviceChangesButIgnoreQueuedEventsAfterStop() {
        val speaker = AudioDeviceInfo.TYPE_BUILTIN_SPEAKER
        var devices = listOf(speaker)
        val outputs = mutableListOf<ReturnOutput?>()
        var requests = 0
        var unsubscribes = 0
        var releases = 0
        lateinit var refresh: () -> Unit
        val watch = ReturnRouteWatch(
            subscribe = { callback -> refresh = callback; { unsubscribes++ } },
            route = { requests++; ReturnRoute.choose(devices) },
            publish = { outputs.add(it) }, release = { releases++ })
        watch.start()
        devices = listOf(speaker, AudioDeviceInfo.TYPE_WIRED_HEADPHONES)
        refresh()
        devices = listOf(speaker, AudioDeviceInfo.TYPE_BLUETOOTH_SCO)
        refresh() // A different headset also needs a new request, but not a duplicate UI notification.
        devices = listOf(speaker)
        refresh()
        watch.stop()
        watch.stop()
        refresh()
        assertEquals(4, requests)
        assertEquals(1, unsubscribes)
        assertEquals(1, releases)
        assertEquals(listOf(ReturnOutput.SPEAKER, ReturnOutput.HEADPHONES, ReturnOutput.SPEAKER, null), outputs)
    }

    @Test fun initialRouteAndCleanupStillRunWhenRegistrationFails() {
        val outputs = mutableListOf<ReturnOutput?>()
        var released = false
        val watch = ReturnRouteWatch(subscribe = { error("no callback") }, route = { ReturnOutput.SPEAKER },
            publish = { outputs.add(it) }, release = { released = true })
        watch.start()
        watch.stop()
        assertEquals(listOf(ReturnOutput.SPEAKER, null), outputs)
        assertTrue(released)
    }
}
