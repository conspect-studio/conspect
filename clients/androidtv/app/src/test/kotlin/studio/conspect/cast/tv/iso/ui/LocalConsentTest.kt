package studio.conspect.cast.tv.iso.ui

import org.junit.Assert.*
import org.junit.Test

class LocalConsentTest {
    @Test fun busyBeforeStartKeepsPreviewButCannotQueueRecording() {
        val gate = LocalConsent()
        gate.openPreview(true, true)
        gate.surfaceReady()
        gate.live()
        assertFalse(gate.start(busy = true))
        assertTrue(gate.enabled)
        assertFalse(gate.handoff(true, true, busy = false))
        assertTrue(gate.start(busy = false)) // a fresh tap
    }

    @Test fun busyWhileCameraClosesPermanentlyInvalidatesHandoff() {
        val gate = LocalConsent()
        gate.openPreview(true, true)
        gate.surfaceReady()
        gate.live()
        assertTrue(gate.start(busy = false))
        assertFalse(gate.handoff(true, true, busy = true))
        assertFalse(gate.enabled)
        assertFalse(gate.handoff(true, true, busy = false))
    }

    @Test fun permissionDoesNotAuthorizePreviewOrRecording() {
        val gate = LocalConsent()
        assertFalse(gate.openPreview(foreground = true, permitted = false))
        assertFalse(gate.openPreview(foreground = false, permitted = true))
        assertFalse(gate.surfaceReady())
        assertFalse(gate.start())
        assertFalse(gate.handoff(true, true))
        assertFalse(gate.enabled)
    }

    @Test fun onlyFreshStartAfterLivePreviewCanTransferOnce() {
        val gate = LocalConsent()
        assertTrue(gate.openPreview(true, true))
        assertTrue(gate.surfaceReady())
        assertFalse(gate.surfaceReady())
        assertFalse(gate.start())
        assertTrue(gate.live())
        assertTrue(gate.start())
        assertFalse(gate.start())
        assertTrue(gate.handoff(true, true))
        assertFalse(gate.handoff(true, true))
        assertTrue(gate.enabled)
        gate.revoke()
        assertFalse(gate.enabled)
    }

    @Test fun lockOrPermissionLossInvalidatesPendingCallback() {
        for (step in 0..5) {
            val gate = LocalConsent()
            gate.openPreview(true, true)
            if (step == 0) gate.revoke()
            gate.surfaceReady()
            if (step == 1) gate.revoke()
            gate.live()
            if (step == 2) gate.revoke()
            gate.start()
            if (step == 3) gate.revoke()
            assertFalse(gate.handoff(step != 4, step != 5))
            assertFalse(gate.enabled)
            assertFalse(gate.openPreview(true, true)) // new session required
        }
    }
}
