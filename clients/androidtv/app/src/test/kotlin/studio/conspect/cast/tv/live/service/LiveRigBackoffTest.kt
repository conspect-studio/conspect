package studio.conspect.cast.tv.live.service

import android.app.Application
import android.media.Image
import android.os.Handler
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import studio.conspect.cast.tv.iso.store.IsoClipStore
import studio.conspect.cast.tv.live.media.EncoderSwap
import studio.conspect.cast.tv.live.media.FrameSink
import studio.conspect.cast.tv.live.media.LiveVideoConfig
import studio.conspect.cast.tv.live.media.LiveVideoEncoder
import studio.conspect.cast.tv.live.media.PublishClock
import studio.conspect.cast.tv.live.moq.MoqPublisher
import studio.conspect.cast.tv.live.moq.MoqTls
import studio.conspect.cast.tv.live.session.LegFailure
import studio.conspect.cast.tv.live.session.Lease
import studio.conspect.cast.tv.live.session.LeaseRefused
import studio.conspect.cast.tv.live.session.LeaseSource
import java.time.Duration
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong

/**
 * A part rebuilt on its own (the camera and mic keep running) must count as started, so a healthy run forgives
 * earlier failures, while faults in quick succession still back off.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
@LooperMode(LooperMode.Mode.PAUSED)
class LiveRigBackoffTest {
    @Test fun stopDuringFaultBackoffWaitsForDetachedFileAcknowledgement() = withRig(iso = true, mic = false) {
        // The first fault restarts immediately. The second detaches the take for a 500 ms backoff.
        checkNotNull(takes.last().onFault).invoke()
        queue.idle()
        val detached = takes.last()
        val closing = CountDownLatch(1)
        var publish: (() -> Unit)? = null
        detached.delayFault = { done -> publish = done; closing.countDown() }
        checkNotNull(detached.onFault).invoke()
        queue.idle()
        assertTrue(closing.await(5, TimeUnit.SECONDS))
        val saved = CountDownLatch(1)
        rig.stopIso { saved.countDown() }
        queue.idle()
        assertEquals(1L, saved.count)
        checkNotNull(publish).invoke()
        assertTrue(saved.await(5, TimeUnit.SECONDS))
        advance(1_000)
        assertEquals(2, takes.size)
    }

    @Test fun videoEncoderRebuildIsForgivenAfterAHealthyRun() = withRig(iso = false, mic = false) {
        val swapField = LiveRig::class.java.getDeclaredField("swap").apply { isAccessible = true }
        @Suppress("UNCHECKED_CAST")
        val swap = swapField.get(rig) as EncoderSwap<LiveVideoEncoder>
        checkBackoff({ fail("videoEncoderFailed") }, { swap.current })

        // Stop live fences the rebuild that is still waiting for its backoff.
        fail("videoEncoderFailed")
        rig.stopLive()
        advance(61_000)
        assertNull(swap.current)
    }

    @Test fun audioEncoderRebuildIsForgivenAfterAHealthyRun() = withRig(iso = false, mic = true) {
        val encoder = LiveRig::class.java.getDeclaredField("aenc").apply { isAccessible = true }
        checkBackoff({ fail("audioEncoderFailed") }, { encoder.get(rig) })

        fail("audioEncoderFailed")
        rig.stopLive()
        advance(61_000)
        assertNull(encoder.get(rig))
    }

    @Test fun isoRebuildIsForgivenAfterAHealthyRun() = withRig(iso = true, mic = false) {
        var alerts = 0
        rig.onIsoStalled = { alerts++ }
        checkBackoff({
            val take = takes.last()
            checkNotNull(take.onFault).invoke()
            queue.idle()
        }, { takes.last().takeIf { it.onFault != null && !it.faulted() } })
        assertEquals(1, alerts)
        assertFalse(rig.isoRecording)
        assertNotNull(rig.isoProblem)
        takes.last().bytes = 1024L
        advance(1_000)
        assertFalse(rig.isoRecording)
        takes.last().fragments = 1
        advance(1_000)
        assertTrue(rig.isoRecording)
        assertNull(rig.isoProblem)
        checkNotNull(takes.last().onFault).invoke()
        queue.idle()
        assertEquals(2, alerts)
    }

    @Test fun aMicFailureReachesTheRunningTakeEachTime() = withRig(iso = true, mic = true) {
        val take = takes.single()
        fail("audioFailed")
        assertEquals(1, take.micFailures)
        advance(61_000) // the mic was started again
        fail("audioFailed")
        assertEquals(2, take.micFailures)
        assertEquals("the take goes on", 1, takes.size)
    }

    @Test fun aMicFailureWithoutATakeIsOnlyTheMics() = withRig(iso = false, mic = true) {
        fail("audioFailed")
        assertTrue(takes.isEmpty())
    }

    /** The camera gives nothing while the mic keeps the file growing. */
    private fun Fixture.stopCamera(): Take {
        val take = takes.last()
        take.pictures = 30
        repeat(4) { take.bytes += 1024; take.fragments += 1; advance(1_000) }
        return take
    }

    @Test fun aCameraStallIsNamedAndClearsWhenPicturesReturn() = withRig(iso = true, mic = true) {
        val alerts = mutableListOf<IsoStall>()
        rig.onIsoStalled = { alerts += it }
        val take = stopCamera()
        assertEquals(listOf(IsoStall.CAMERA), alerts)
        assertEquals(IsoStall.CAMERA, rig.isoStall)
        assertEquals(IsoStall.CAMERA.problem, rig.isoProblem)
        assertFalse(rig.isoRecording)
        take.pictures = 60
        take.bytes += 1024
        advance(1_000)
        assertNull(rig.isoStall)
        assertTrue(rig.isoRecording)
        assertEquals("ISO video has gaps · the take is incomplete", rig.isoProblem)
        assertEquals(1, alerts.size)
    }

    @Test fun aRecorderFaultDuringACameraStallIsTheStorageAlarm() = withRig(iso = true, mic = true) {
        val alerts = mutableListOf<IsoStall>()
        rig.onIsoStalled = { alerts += it }
        checkNotNull(stopCamera().onFault).invoke()
        queue.idle()
        assertEquals(listOf(IsoStall.CAMERA, IsoStall.STORAGE), alerts)
        assertEquals(IsoStall.STORAGE.problem, rig.isoProblem)
        assertEquals(2, takes.size)
        // The replacement has no picture yet either, which does not prove that storage works.
        takes.last().pictures = 0
        advance(1_000)
        assertEquals(IsoStall.STORAGE.problem, rig.isoProblem)
        assertEquals(2, alerts.size)
    }

    /** [part] is the running instance, or null while a rebuild is waiting. */
    private fun Fixture.checkBackoff(fault: () -> Unit, part: () -> Any?) {
        assertNotNull("part did not start", part())
        fault() // first failure: at once
        assertNotNull(part())

        clock.addAndGet(31_000) // the rebuilt part ran healthily
        fault()
        assertNotNull("a healthy run must be forgiven: rebuild at once", part())

        fault() // at once again after the last rebuild: the second rung
        assertNull(part())
        advance(499)
        assertNull(part())
        advance(1)
        assertNotNull(part())

        fault() // still unhealthy: the third rung
        advance(999)
        assertNull(part())
        advance(1)
        assertNotNull(part())
    }

    private fun withRig(iso: Boolean, mic: Boolean, block: Fixture.() -> Unit) {
        val hold = CountDownLatch(1)
        // The publisher never gets a lease, so it reports nothing and the supervisor stays out of the way.
        val leases = object : LeaseSource {
            override fun acquire(): Lease {
                hold.await()
                throw LeaseRefused(LegFailure.Network("fixture"))
            }
            override fun release(lease: Lease) = Unit
        }
        val clock = AtomicLong(1_000)
        val takes = mutableListOf<Take>()
        val rig = LiveRig(Camera(), if (mic) Mic() else null, LiveVideoConfig(320, 180, 30, 500_000),
            { v, a, asc, key, view, _ ->
                MoqPublisher(leases, MoqTls(), v, a, 320 to 180, audioConfig = asc, quality = null,
                    requestKeyframe = key, applyQuality = {}, onView = view)
            }, onChanged = {}, nowMs = { clock.get() }, isoFor = LiveRig.IsoTakeFactory { _, _, _, ready, _ ->
                ready(Take().also { takes += it })
            })
        val handler = LiveRig::class.java.getDeclaredField("h").apply { isAccessible = true }.get(rig) as Handler
        val fixture = Fixture(rig, handler, clock, takes)
        fixture.queue.pause()
        try {
            rig.start(LiveIntent("engine", "source", camera = true, mic = mic, iso = iso,
                returnOn = false, startedAtMs = 1))
            fixture.queue.idle()
            fixture.block()
        } finally {
            try {
                rig.release()
                fixture.queue.idle()
            } finally {
                hold.countDown()
            }
        }
    }

    private class Fixture(val rig: LiveRig, val handler: Handler, val clock: AtomicLong, val takes: List<Take>) {
        val queue = shadowOf(handler.looper)

        fun advance(ms: Long) {
            clock.addAndGet(ms)
            queue.idleFor(Duration.ofMillis(ms))
        }

        /** Report an encoder failure on the rig thread, then run what is due now. */
        fun fail(method: String) {
            val m = LiveRig::class.java.getDeclaredMethod(method, Exception::class.java).apply { isAccessible = true }
            handler.post { m.invoke(rig, IllegalStateException("fixture")) }
            queue.idle()
        }
    }

    private class Camera : VideoSource {
        override val domain = PublishClock.Domain.MONOTONIC
        override fun start(encoder: FrameSink, cfg: LiveVideoConfig, failed: (Exception) -> Unit) = Unit
        override fun stop() = Unit
    }

    private class Mic : AudioSource {
        override fun start(sink: (ShortArray, Long) -> Unit, failed: (Exception) -> Unit) = Unit
        override fun stop() = Unit
    }

    private class Take : LiveRig.IsoTake {
        var delayFault: ((() -> Unit) -> Unit)? = null
        override fun closeAfterFault(done: () -> Unit) = delayFault?.invoke(done) ?: done()
        private var listener: (() -> Unit)? = null
        private var fired = false
        override var onFault: (() -> Unit)?
            get() = listener?.let { l -> { fired = true; l() } }
            set(v) { listener = v }
        fun faulted() = fired
        override val framesDropped = 0L
        override var bytes = 0L
        override var fragments = 0
        var micFailures = 0
        override fun micFailed() { micFailures++ }
        var pictures: Long? = null
        override val picturesEncoded: Long? get() = pictures
        override fun frame(image: Image) = Unit
        override fun frameFilled(ns: Long, waitMs: Long, fill: (Array<Image.Plane>) -> Unit) = Unit
        override fun pcm(block: ShortArray, us: Long) = Unit
        override fun close(status: IsoClipStore.Status) = Unit
    }
}
