package studio.conspect.cast.tv.live.media

import android.app.Application
import org.junit.Assert.assertEquals
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.junit.Rule
import org.junit.rules.TemporaryFolder
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** A recorder whose construction throws has no owner to call finish(): it must give back all it had taken. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class RigIsoRecorderConstructionTest {
    @get:Rule val files = TemporaryFolder()

    private class Probe(private val failAt: String? = null) : RigIsoRecorderHooks {
        val boom = IllegalStateException("injected")
        val acquired = mutableListOf<String>()
        val released = mutableListOf<String>()
        override fun acquired(name: String) {
            acquired += name
            if (name == failAt) throw boom
        }
        override fun released(name: String) { released += name }
    }

    private fun isoThreads(): Set<Thread> =
        Thread.getAllStackTraces().keys.filter { it.name in setOf("rig-iso", "rig-iso-audio", "rig-iso-file") }.toSet()

    private fun construct(probe: Probe, width: Int = 640): Throwable? = runCatching {
        val recorder = RigIsoRecorder(files.newFile(), width, 360, 30, microphone = true, rotationDegrees = 0,
            stamp = { it / 1_000 }, onError = { throw AssertionError("onError from a failed construction", it) },
            hooks = probe)
        // If a regression bypasses the injected failure, do not leave the unexpectedly live recorder behind.
        recorder.finish {}
    }.exceptionOrNull()

    private fun assertNoThreadsLeft(before: Set<Thread>) {
        val left = isoThreads() - before
        left.forEach { it.join(2_000) }
        assertTrue("threads left: ${left.filter { it.isAlive }.map { it.name }}", left.none { it.isAlive })
    }

    @Test fun rejectedArgumentsTakeNothing() {
        val before = isoThreads()
        val probe = Probe()
        assertTrue(construct(probe, width = 641) is IllegalArgumentException)
        assertEquals(emptyList<String>(), probe.acquired)
        assertNoThreadsLeft(before)
    }

    @Test fun failureAfterAnyStepReleasesEverythingTakenSoFarNewestFirst() {
        val owned = listOf("video-thread", "audio-thread", "file-thread", "video-codec", "audio-codec")
        for (step in owned + listOf("video-started", "audio-started")) {
            val before = isoThreads()
            val probe = Probe(failAt = step)
            assertSame("at $step", probe.boom, construct(probe))
            assertEquals("at $step", probe.acquired.filter { it in owned }.reversed(), probe.released)
            assertNoThreadsLeft(before)
        }
    }
}
