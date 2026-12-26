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
}
