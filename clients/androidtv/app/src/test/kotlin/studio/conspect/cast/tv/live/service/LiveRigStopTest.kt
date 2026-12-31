package studio.conspect.cast.tv.live.service

import android.app.Application
import android.media.Image
import android.os.Handler
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.live.media.FrameSink
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.media.PublishClock
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.moq.MoqTls
import studio.conspect.cast.tv.live.session.LegFailure
import studio.conspect.cast.tv.live.session.LegState
import studio.conspect.cast.tv.live.session.Lease
import studio.conspect.cast.tv.live.session.LeaseRefused
import studio.conspect.cast.tv.live.session.LeaseSource
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
@LooperMode(LooperMode.Mode.PAUSED)
class LiveRigStopTest {
    @Test fun encodingHoldRetriesWhileLive() = checkEncodingRetry(stopLive = false)

    @Test fun stopLiveDoesNotReopenPublisherWhenEncodingRetryComesDue() = checkEncodingRetry(stopLive = true)

    private fun checkEncodingRetry(stopLive: Boolean) {
        val held = CountDownLatch(1)
        val publishers = AtomicInteger()
        val camera = Camera()
        val take = Take()
        val leases = object : LeaseSource {
            override fun acquire(): Lease = throw LeaseRefused(LegFailure.Codec("fixture refuses video"))
            override fun release(lease: Lease) = Unit
        }
        // A single video rung and no audio: an encoding refusal schedules a slow retry of the publisher.
        val rig = LiveRig(camera, null, LiveVideoConfig(320, 180, 30, 500_000), { v, a, asc, key, view, _ ->
            publishers.incrementAndGet()
            MoqPublisher(leases, MoqTls(), v, a, 320 to 180, audioConfig = asc, quality = null,
                requestKeyframe = key, applyQuality = {}, onView = {
                    view(it)
                    if (it.leg is LegState.Held) held.countDown()
                })
        }, onChanged = {}, isoFor = LiveRig.IsoTakeFactory { _, _, _, ready, _ -> ready(take) })
        // Drive the real rig queue without making its Handler part of the production interface.
        val handler = LiveRig::class.java.getDeclaredField("h").apply { isAccessible = true }.get(rig) as Handler
        val queue = shadowOf(handler.looper)
        queue.pause()
        try {
            rig.start(LiveIntent("engine", "source", camera = true, mic = false, iso = true,
                returnOn = false, startedAtMs = 1))
            queue.idle()
            assertTrue("publisher did not report an encoding hold", held.await(5, TimeUnit.SECONDS))
            queue.idle()
            assertEquals(1, publishers.get())
            assertTrue(rig.isoRecording)

            if (stopLive) {
                rig.stopLive()
                queue.idle()
            }
            queue.idleFor(61, TimeUnit.SECONDS)

            assertEquals("publisher count after encoding retry (stopLive=$stopLive)",
                if (stopLive) 1 else 2, publishers.get())
            if (stopLive) assertFalse(rig.liveVideoWanted())
            // The fixture supplies no continuous frames, so the storage watchdog can mark it stalled.
            // The same take must still receive a new camera frame after live has stopped.
            val frames = take.frames.get()
            checkNotNull(camera.sink).offerFilled(System.nanoTime(), { true }, 5) { }
            assertEquals(frames + 1, take.frames.get())
        } finally {
            rig.release()
            queue.idle()
        }
    }

    private class Camera : VideoSource {
        override val domain = PublishClock.Domain.MONOTONIC
        @Volatile var sink: FrameSink? = null
        override fun start(encoder: FrameSink, cfg: LiveVideoConfig, failed: (Exception) -> Unit) { sink = encoder }
        override fun stop() { sink = null }
    }

    private class Take : LiveRig.IsoTake {
        val frames = AtomicInteger()
        override val framesDropped = 0L
        override val bytes: Long get() = frames.get().toLong()
        override fun frame(image: Image) = Unit
        override fun frameFilled(ns: Long, waitMs: Long, fill: (Array<Image.Plane>) -> Unit) { frames.incrementAndGet() }
        override fun pcm(block: ShortArray, us: Long) = Unit
        override fun close(status: IsoClipStore.Status) = Unit
    }
}
