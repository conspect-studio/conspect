package studio.conspect.cast.tv.live.service

import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit.MILLISECONDS
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.TimeoutException

class WatchdogRecoveryTest {
    @get:Rule val folder = TemporaryFolder()
    private val a = LiveIntent("engine", "source", true, true, true, false, 123L, watchId = "a")
    // Identical wall clock and destination, but a different start.
    private val b = a.copy(watchId = "b")

    @Test fun replacementDuringExitLookupDoesNotPostOrEndReplacement() {
        val store = LiveIntentStore(folder.newFile())
        store.save(a)
        val binding = checkNotNull(WatchdogBinding.from(a))
        store.save(b)
        for (exit in ExitKind.entries) {
            assertFalse(InterruptionRecovery.restore(store, binding::matches, exit, 0L) { fail("stale effect: $it") })
        }
        assertEquals(b, store.load())
    }

    @Test fun replacementAfterAnnouncementDoesNotWithdrawAlertOrOverwriteOutcome() {
        val store = LiveIntentStore(folder.newFile())
        val binding = checkNotNull(WatchdogBinding.from(a))
        store.save(a)
        val effects = mutableListOf<RecoveryEffect>()
        assertTrue(InterruptionRecovery.restore(store, binding::matches, ExitKind.OTHER, 0L) { effects += it })
        assertEquals(listOf(RecoveryEffect.Post(false)), effects)
        store.save(b)
        assertFalse(InterruptionRecovery.correct(store, binding) { fail("stale effect: $it") })
        assertEquals(b, store.load())
    }

    @Test fun matchingLateCorrectionUsesLatestSavedFieldsAndEndsThatBroadcast() {
        val store = LiveIntentStore(folder.newFile())
        val binding = checkNotNull(WatchdogBinding.from(a))
        val heartbeat = a.copy(sent = true, aliveAtMs = 567L, sending = false)
        store.save(heartbeat)
        val effects = mutableListOf<RecoveryEffect>()
        assertTrue(InterruptionRecovery.correct(store, binding) { effects += it })
        assertEquals(listOf(RecoveryEffect.Record(OutcomeRecord.afterDeath(Outcome.STOPPED_BY_YOU, heartbeat, 567L)), RecoveryEffect.Cancel), effects)
        assertNull(store.load())
        assertFalse(InterruptionRecovery.correct(store, binding) { fail("duplicate effect: $it") })
    }

    @Test fun replacementWaitsForAllRecoveryEffectsAcrossStoreInstances() {
        val file = folder.newFile()
        val store = LiveIntentStore(file)
        val replacementStore = LiveIntentStore(file)
        val outcomes = OutcomeStore(folder.newFile())
        store.save(a)
        val binding = checkNotNull(WatchdogBinding.from(a))
        val effectEntered = CountDownLatch(1)
        val releaseEffect = CountDownLatch(1)
        val writerEntered = CountDownLatch(1)
        val correction = FutureTask {
            InterruptionRecovery.correct(store, binding) {
                if (it is RecoveryEffect.Record) outcomes.record(it.record)
                if (it == RecoveryEffect.Cancel) {
                    effectEntered.countDown()
                    assertTrue(releaseEffect.await(5, SECONDS))
                }
            }
        }
        val replacement = FutureTask {
            writerEntered.countDown()
            replacementStore.save(b) { outcomes.clear() }
        }
        Thread(correction).start()
        try {
            assertTrue(effectEntered.await(5, SECONDS))
            Thread(replacement).start()
            assertTrue(writerEntered.await(5, SECONDS))
            assertThrows(TimeoutException::class.java) { replacement.get(100, MILLISECONDS) }
        } finally {
            releaseEffect.countDown()
        }
        assertTrue(correction.get(5, SECONDS))
        replacement.get(5, SECONDS)
        assertEquals(b, store.load())
        assertNull(outcomes.peek())
    }

    @Test fun replacementFromAnotherProcessWaitsForRecoveryEffects() {
        val file = folder.newFile()
        val store = LiveIntentStore(file)
        store.save(a)
        val binding = checkNotNull(WatchdogBinding.from(a))
        val java = File(System.getProperty("java.home"), "bin/java").path
        val classes = listOf(ReplacementProcess::class.java, LiveIntentStore::class.java,
            kotlin.Unit::class.java, org.json.JSONObject::class.java).joinToString(File.pathSeparator) {
            File(it.protectionDomain.codeSource.location.toURI()).path
        }
        val replacement = ProcessBuilder(java, "-cp", classes, ReplacementProcess::class.java.name, file.path)
            .redirectErrorStream(true).start()
        try {
            val output = replacement.inputStream.bufferedReader()
            assertTrue(InterruptionRecovery.correct(store, binding) {
                if (it == RecoveryEffect.Cancel) {
                    replacement.outputStream.close()
                    val ready = FutureTask { output.readLine() }
                    Thread(ready).apply { isDaemon = true }.start()
                    assertEquals("ready", ready.get(5, SECONDS))
                    assertFalse(replacement.waitFor(100, MILLISECONDS))
                }
            })
            assertTrue(replacement.waitFor(5, SECONDS))
            assertEquals(output.readText(), 0, replacement.exitValue())
            assertEquals(b, store.load())
        } finally {
            replacement.destroyForcibly()
        }
    }

    object ReplacementProcess {
        @JvmStatic fun main(args: Array<String>) {
            System.`in`.read()
            println("ready")
            LiveIntentStore(File(args.single())).save(LiveIntent("engine", "source", true, true, true, false,
                123L, watchId = "b"))
        }
    }
}
