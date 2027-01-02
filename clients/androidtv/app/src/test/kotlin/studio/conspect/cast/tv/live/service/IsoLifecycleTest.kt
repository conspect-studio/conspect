package studio.conspect.cast.tv.live.service

import org.junit.Assert.*
import org.junit.Test

class IsoLifecycleTest {
    @Test fun initialStartIsWantedAndOpeningUntilTakeIsAccepted() {
        val life = IsoLifecycle()
        val opening = life.start()

        assertTrue(life.wanted)
        assertTrue(life.isCurrent(opening))
        assertTrue(life.isOpening(opening))
        assertTrue(life.accepted(opening))
        assertTrue(life.acceptedCurrent(opening))
    }

    @Test fun stopFencesInflightReadyAndFailureAndRetryRequiresNewIntent() {
        val life = IsoLifecycle()
        val opening = life.start()
        assertTrue(life.isCurrent(opening))
        val stopped = life.stop()
        assertFalse(life.accepted(opening))
        assertFalse(life.failed(opening))
        assertFalse(life.isCurrent(opening))
        assertFalse(life.wanted)

        val retry = life.restart()
        assertTrue(life.isCurrent(retry))
        assertTrue(life.isOpening(retry))
        assertFalse(life.isCurrent(stopped))
        assertTrue(life.accepted(retry))
        assertTrue(life.acceptedCurrent(retry))
        assertFalse(life.isOpening(retry))
        assertFalse(life.failed(retry))
        val restarted = life.restart()
        assertFalse(life.acceptedCurrent(retry))
        assertTrue(life.isCurrent(restarted))
    }

    @Test fun failureIsTerminalUntilAnExplicitRestart() {
        val life = IsoLifecycle()
        val token = life.start()
        assertTrue(life.failed(token))
        assertFalse(life.wanted)
        assertFalse(life.isCurrent(token))
        assertFalse(life.failed(token))
        val retry = life.restart()
        assertTrue(life.isCurrent(retry))
        assertTrue(life.isOpening(retry))
    }
}
