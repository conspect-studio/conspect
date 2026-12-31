package studio.conspect.cast.tv.live.session

import android.app.Application
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.moq.MoqTls
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference

/** #1081: an AAC encoder that gives no config is a sound fault, never a video one. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class AudioConfigFailureTest {
    private class Dial(val leases: Int, val held: LegState.Held?)

    /** Dials once with no AAC config, on a clock that runs the 5 s wait out at once; the lease is then refused. */
    private fun dial(video: Boolean): Dial {
        val acquired = AtomicInteger()
        val held = AtomicReference<LegState.Held?>()
        val done = CountDownLatch(1)
        val clock = AtomicLong()
        val leases = object : LeaseSource {
            override fun acquire(): Lease {
                acquired.incrementAndGet()
                done.countDown()
                throw LeaseRefused(LegFailure.Network("fixture"))
            }
            override fun release(lease: Lease) = Unit
        }
        val publisher = MoqPublisher(leases, MoqTls(), video, true, 320 to 180, audioConfig = { null }, quality = null,
            requestKeyframe = {}, applyQuality = {}, nowMs = { clock.addAndGet(1_000) }, onView = {
                (it.leg as? LegState.Held)?.let { h -> held.set(h); done.countDown() }
            })
        try {
            publisher.start()
            assertTrue("the dial neither asked for a lease nor held", done.await(5, TimeUnit.SECONDS))
            return Dial(acquired.get(), held.get())
        } finally {
            publisher.stop()
        }
    }

    @Test fun cameraAndMicDialsThePictureWithoutTheAudioConfig() {
        val d = dial(video = true)
        assertEquals(1, d.leases)
        assertEquals(null, d.held)
    }

    @Test fun aLaterDialAsksForTheConfigOnceAndDoesNotHoldThePicture() {
        val asked = AtomicInteger()
        val atLease = java.util.concurrent.CopyOnWriteArrayList<Int>()
        val twice = CountDownLatch(2)
        val clock = AtomicLong()
        val leases = object : LeaseSource {
            override fun acquire(): Lease {
                atLease.add(asked.get())
                twice.countDown()
                throw LeaseRefused(LegFailure.Network("fixture"))
            }
            override fun release(lease: Lease) = Unit
        }
        val publisher = MoqPublisher(leases, MoqTls(), true, true, 320 to 180,
            audioConfig = { asked.incrementAndGet(); null }, quality = null,
            requestKeyframe = {}, applyQuality = {}, nowMs = { clock.addAndGet(1_000) }, onView = {})
        try {
            publisher.start()
            assertTrue("no redial", twice.await(10, TimeUnit.SECONDS))
            assertTrue("the first dial waits for the config", atLease[0] > 1)
            assertEquals(1, atLease[1] - atLease[0])
        } finally {
            publisher.stop()
        }
    }

    @Test fun micOnlyHoldsWithoutALeaseAndNamesTheAudioConfig() {
        val d = dial(video = false)
        assertEquals(0, d.leases)
        assertEquals(LegFailure.Codec(LiveSupervisor.NO_AUDIO_CONFIG), d.held?.failure)
    }

    @Test fun aMissingAudioConfigNeverStepsTheVideoDownAndRetries() {
        val s = LiveSupervisor(LiveSupervisor.ladder(VideoStep(1280, 720, 30)), wantAudio = true)
        val before = s.encoding
        var now = 0L
        // More failures than the ladder has rungs: the old path ended at sound only.
        repeat(6) {
            val fx = s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.Codec(LiveSupervisor.NO_AUDIO_CONFIG),
                HoldKind.ENCODING, now))
            now = (fx.single() as SupEffect.ScheduleTick).atMs
            assertEquals(listOf(SupEffect.Resume(LegId.PUBLISH)), s.on(SupEvent.Tick(now)))
            assertEquals(before, s.encoding)
        }
        assertTrue(s.notices.isEmpty())
    }

    @Test fun inTheSoundOnlyFallbackAMissingConfigStillGoesBackToThePicture() {
        val top = VideoStep(1280, 720, 30)
        val s = LiveSupervisor(listOf(top), wantAudio = true)
        fun hold(detail: String, now: Long) =
            s.on(SupEvent.LegHeld(LegId.PUBLISH, LegFailure.Codec(detail), HoldKind.ENCODING, now))
        hold("video refused", 0)
        assertEquals(Encoding(null, true), s.encoding)
        val at = (hold(LiveSupervisor.NO_AUDIO_CONFIG, 0).single() as SupEffect.ScheduleTick).atMs
        assertEquals(listOf(SupEffect.Reconfigure(Encoding(top, true))), s.on(SupEvent.Tick(at)))
    }
}
