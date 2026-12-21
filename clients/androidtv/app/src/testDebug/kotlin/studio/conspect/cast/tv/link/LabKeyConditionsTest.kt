package studio.conspect.cast.tv.link

import org.junit.Assert.*
import org.junit.Test

class LabKeyConditionsTest {
    private val ready = LabKeyConditions(explicit = true, debug = true, api36 = true, arm64 = true,
        nonEmulated = true, airplane = true, disconnected = true, cameraDenied = true, micDenied = true)

    @Test fun eachMissingPreconditionRefusesThePhysicalLabRun() {
        assertTrue(ready.permitsProbe())
        listOf(ready.copy(explicit = false), ready.copy(debug = false), ready.copy(api36 = false),
            ready.copy(arm64 = false), ready.copy(nonEmulated = false), ready.copy(airplane = false),
            ready.copy(disconnected = false), ready.copy(cameraDenied = false), ready.copy(micDenied = false))
            .forEach { assertFalse(it.permitsProbe()) }
    }

    @Test fun softwareAndUnknownAreNotHardwareEvidence() {
        for (level in listOf("software", "unknown", "TEE", "", "strongbox,extra")) {
            assertFalse(ready.hardwareReported(level))
        }
        for (level in listOf("tee", "strongbox")) {
            assertTrue(ready.hardwareReported(level))
            assertFalse(ready.copy(disconnected = false).hardwareReported(level))
        }
    }
}
