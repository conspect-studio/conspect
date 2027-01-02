package studio.conspect.cast.tv.live.service

import org.junit.Assert.assertEquals
import org.junit.Test

class LiveIntentHeartbeatTest {
    @Test fun stampsFreshHeartbeatMetadataAndPreservesSentAndCurrentRunFlags() {
        val stoppedIso = LiveIntent("eng", "src", camera = true, mic = true, iso = false, returnOn = false,
            startedAtMs = 5, aliveAtMs = 10, sending = true, sent = true, batteryPercent = 27, charging = false)
        val stamped = LiveIntentHeartbeat.stamp(stoppedIso, nowMs = 90_000, batteryPercent = 18,
            charging = true, everSent = false)

        assertEquals(90_000L, stamped.aliveAtMs)
        assertEquals(18, stamped.batteryPercent)
        assertEquals(true, stamped.charging)
        assertEquals(true, stamped.sent)
        assertEquals(false, stamped.iso)
        assertEquals(true, stamped.sending)
        assertEquals(false, stamped.returnOn)
    }

    @Test fun stampsEverSentWithoutChangingOtherIntentFields() {
        val initial = LiveIntent("eng", "src", camera = true, mic = true, iso = true, returnOn = true,
            startedAtMs = 5, sent = false)
        val stamped = LiveIntentHeartbeat.stamp(initial, nowMs = 123, batteryPercent = -1,
            charging = false, everSent = true)

        assertEquals(initial.copy(aliveAtMs = 123, sent = true, batteryPercent = -1, charging = false), stamped)
    }
}
