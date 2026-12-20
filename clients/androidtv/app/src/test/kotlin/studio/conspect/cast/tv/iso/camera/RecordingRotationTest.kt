package studio.conspect.cast.tv.iso.camera

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class RecordingRotationTest {
    @Test fun clockwiseFileHintUsesTheCaptureDisplayWithoutMirroring() {
        val rear = listOf(90, 0, 270, 180)
        val front = listOf(270, 0, 90, 180)
        for (turn in 0..3) {
            assertEquals(rear[turn], recordingRotation(90, turn, false))
            assertEquals(front[turn], recordingRotation(270, turn, true))
            for (sensor in listOf(0, 90, 180, 270)) {
                val backHint = recordingRotation(sensor, turn, false)
                val frontHint = recordingRotation(sensor, turn, true)
                assertEquals(sensor, (backHint + 90 * turn) % 360)
                assertEquals(sensor, (frontHint + 360 - 90 * turn) % 360)
                assertEquals(true, backHint in 0..270 && frontHint in 0..270)
            }
        }
    }

    @Test fun rejectsDegreesPassedAsSurfaceRotationAndInvalidSensorAngles() {
        for (turn in listOf(-1, 4, 90, 180, 270)) {
            assertThrows(IllegalArgumentException::class.java) { recordingRotation(90, turn, false) }
        }
        for (sensor in listOf(-90, 1, 45, 360)) {
            assertThrows(IllegalArgumentException::class.java) { recordingRotation(sensor, 0, true) }
        }
    }
}
