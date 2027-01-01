package studio.conspect.cast.tv.live.moq

import android.app.Application
import dev.moq.Moq
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestCoroutineScheduler
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import studio.conspect.cast.tv.live.media.EncodedUnit
import studio.conspect.cast.tv.live.media.EncoderSwap
import studio.conspect.cast.tv.live.session.EngineHttp
import studio.conspect.cast.tv.live.session.EnginePublishLeases
import studio.conspect.cast.tv.live.session.EngineResponse
import studio.conspect.cast.tv.live.session.LegFailure
import studio.conspect.cast.tv.live.session.LegState
import studio.conspect.cast.tv.live.session.PersonReason
import uniffi.moq.MoqAudioInit
import uniffi.moq.MoqBroadcastProducer
import uniffi.moq.MoqClient
import uniffi.moq.MoqConnectionStats
import uniffi.moq.MoqFrame
import uniffi.moq.MoqMediaProducer
import uniffi.moq.MoqOriginProducer
import uniffi.moq.MoqRoute
import uniffi.moq.MoqSession
import uniffi.moq.MoqVideoInit
import uniffi.moq.MoqVideoProperties
import uniffi.moq.NoHandle
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong

/**
 * The engine's status is read over blocking HTTP, which outlives the leg that asked. An answer about a leg that has been
 * replaced must not touch its successor; the same answer about the live leg must still end it. No network, no MoQ library.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class MoqPublisherStaleLegTest {
    private class Session : MoqSession(NoHandle) {
        val end = CompletableDeferred<Unit>()
        val broadcast = Broadcast()
        @Volatile var noReplies = false
        @Volatile var repliesResume = false
        var beforeStats: () -> Unit = {}
        private val received = AtomicLong()
        private val sent = AtomicLong()
        override suspend fun closed() { end.await() }
        override fun publish(): MoqOriginProducer = Origin(broadcast)
        override fun shutdown() = Unit
        override fun stats(): MoqConnectionStats {
            beforeStats()
            check(noReplies)
            val replies = if (repliesResume) received.incrementAndGet().toULong() else 0uL
            return MoqConnectionStats(null, null, null, null, null, null, sent.incrementAndGet().toULong(), replies, null)
        }
    }
    private class Client : MoqClient(NoHandle) { override fun cancel() = Unit }
    private class Origin(private val broadcast: Broadcast) : MoqOriginProducer(NoHandle) {
        override fun createBroadcast(path: String): MoqBroadcastProducer = broadcast
    }
    private class Video : MoqMediaProducer(NoHandle) {
        @Volatile var write: () -> Unit = {}
        override fun writeFrame(frame: MoqFrame) = write()
    }
    private class Broadcast : MoqBroadcastProducer(NoHandle) {
        val video = Video()
        val audio = Video()
        override fun publishAudio(init: MoqAudioInit): MoqMediaProducer = audio
        @Volatile var onFinish: () -> Unit = {}
        var description = byteArrayOf()
        override fun publishVideo(init: MoqVideoInit): MoqMediaProducer { description = init.data; return video }
        override fun setVideoProperties(properties: MoqVideoProperties) = Unit
        override fun announce(route: MoqRoute) = Unit
        override fun finish() = onFinish()
    }

    /** One status read: it stays blocked until [answer] completes. */
    private class Read(val lease: String) { val answer = CompletableFuture<String>() }

    /** Lease n is "lease-n". Reads of a lease in [held] block; the others answer [WAITING]. */
    private inner class Engine : EngineHttp {
        val held: MutableSet<String> = java.util.concurrent.ConcurrentHashMap.newKeySet()
        val reads = CopyOnWriteArrayList<Read>()
        val releases = CopyOnWriteArrayList<String>()
        @Volatile var beforeLeaseReply: (Int) -> Unit = {}
        private var leases = 0

        private fun lease(): String {
            val n = synchronized(this) { ++leases }
            beforeLeaseReply(n)
            return """{"lease_id":"lease-$n","generation":$n,"url":"https://engine.test/m?ticket=$n","broadcast":"$SOURCE",""" +
                """"ticket_expires_in_ms":60000,"expires_in_ms":600000,"tracks":{"camera":true,"mic":true}}"""
        }

        override fun call(method: String, url: String, bearer: String?, body: String?, contentType: String): EngineResponse = when (method) {
            "POST" -> EngineResponse(201, lease(), null)
            "GET" -> {
                val read = Read(url.substringAfterLast('/'))
                if (read.lease !in held) read.answer.complete(WAITING)
                reads += read
                EngineResponse(200, read.answer.get(30, TimeUnit.SECONDS), null)
            }
            "DELETE" -> {
                releases += url.substringAfterLast('/')
                EngineResponse(204, null, null)
            }
            else -> EngineResponse(204, null, null)
        }

        fun of(lease: String) = reads.filter { it.lease == lease }
    }

    private val engine = Engine()
    private val sessions = CopyOnWriteArrayList<Session>()
    private val views = CopyOnWriteArrayList<PublishView>()
    /** Runs inside the publisher at each timeline mark. */
    @Volatile private var onMark: (String) -> Unit = {}
    private val publisher = newPublisher()

    private fun newPublisher(clock: () -> Long = CLOCK, dispatcher: CoroutineDispatcher = Dispatchers.IO, audio: Boolean = false, config: (() -> ByteArray?)? = null) =
        MoqPublisher(EnginePublishLeases(engine, "https://engine.test", SOURCE, { "token" }, clock),
        MoqTls(), videoFormat = if (config == null) studio.conspect.cast.tv.live.session.VideoFormat.AVC3 else studio.conspect.cast.tv.live.session.VideoFormat.AVC1,
        videoConfig = config ?: { null }, wantVideo = true, wantAudio = audio, videoHint = 320 to 180, audioConfig = { if (audio) byteArrayOf(0x12, 0x10) else null }, quality = null,
        requestKeyframe = {}, applyQuality = {}, onView = { views += it }, nowMs = clock, timeline = { onMark(it) },
        connect = { _, _ ->
            val session = Session().also { sessions += it }
            // The library's constructor is internal to its module.
            Moq::class.java.getDeclaredConstructor(MoqSession::class.java, MoqClient::class.java)
                .apply { isAccessible = true }.newInstance(session, Client())
        }, dispatcher = dispatcher)

    @After fun end() {
        publisher.stop()
        engine.held.clear()
        engine.reads.forEach { it.answer.complete(WAITING) }
    }

    private val latest: PublishView? get() = views.maxByOrNull { it.sequence }

    private fun await(what: String, check: () -> Boolean) {
        val end = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
        while (!check()) {
            assertTrue("timed out waiting for $what; leg ${latest?.leg}", System.nanoTime() < end)
            Thread.sleep(10)
        }
    }

    private fun live(dials: Int) = await("leg $dials to be live") { sessions.size == dials && latest?.leg is LegState.Live }

    /** Leg 1 is up and its first status poll is waiting for the engine. */
    private fun firstLeg() {
        engine.held += "lease-1"
        publisher.start()
        live(dials = 1)
        await("the first poll") { engine.of("lease-1").size == 1 }
    }

    /** The network goes and comes back: leg 2 replaces leg 1, whose reads are still blocked. */
    private fun replaceLeg() {
        publisher.networkLost()
        publisher.networkChanged()
        live(dials = 2)
    }

    /** Leg 2 goes on being polled, a second later as well, and nothing else was dialled. */
    private fun secondLegIsUntouched() {
        val before = engine.of("lease-2").size
        await("leg 2 to go on") { engine.of("lease-2").size >= before + 2 }
        assertTrue("${latest?.leg}", latest?.leg is LegState.Live)
        assertEquals(2, sessions.size)
        assertEquals("only leg 1 was lost", 1L, publisher.redials)
    }

    @Test fun aWriteThatFailsAfterReplacementCannotLoseTheNewLeg() {
        firstLeg()
        sessions[0].broadcast.video.write = {
            replaceLeg() // The old producer was in writeFrame when its leg went away.
            error("old track closed")
        }
        publisher.video(EncodedUnit(byteArrayOf(1), 1L, true))
        assertEquals(1L, publisher.droppedWrite)
        secondLegIsUntouched()
    }

    @Test fun theLiveLegsWriteFailureStillRedials() {
        firstLeg()
        sessions[0].broadcast.video.write = { error("track closed") }
        publisher.video(EncodedUnit(byteArrayOf(1), 1L, true))
        live(dials = 2)
        assertEquals(1L, publisher.redials)
    }

    @OptIn(ExperimentalCoroutinesApi::class)
    @Test fun avc1ResizeRejectsOldCatalogEvenAcrossAStallSwitch() {
        val scheduler = TestCoroutineScheduler()
        var config = byteArrayOf(1, 2)
        val subject = newPublisher({ scheduler.currentTime }, StandardTestDispatcher(scheduler)) { config.copyOf() }
        val idr = EncodedUnit(byteArrayOf(0, 0, 0, 1, 0x65, 1), 1L, true)
        try {
            subject.start()
            scheduler.runCurrent()
            val first = sessions.single()
            subject.video(idr, config)
            assertEquals(1L, subject.sentVideo)
            first.noReplies = true
            onMark = { if (it.startsWith("switch-announce")) {
                config = byteArrayOf(1, 3) // the second encoder wins during the switch
                subject.video(idr, config)
            } }
            scheduler.advanceTimeBy(StallPolicy.SWITCH_MS + 1_000)
            scheduler.runCurrent()
            assertEquals(1L, subject.stallSwitches)
            assertEquals(1L, subject.droppedOffline)
            assertTrue(sessions.last().broadcast.description.contentEquals(config))
            subject.video(idr, config)
            assertEquals(2L, subject.sentVideo)
            config = byteArrayOf(1, 4) // healthy transport, another resolution step
            repeat(50) { subject.video(idr, config) }
            scheduler.advanceTimeBy(3_000)
            scheduler.runCurrent()
            assertEquals(3, sessions.size)
            assertEquals(51L, subject.droppedOffline)
            assertTrue(sessions.last().broadcast.description.contentEquals(config))
        } finally {
            subject.stop()
            scheduler.advanceUntilIdle()
        }
    }

    @Test fun avc1RejectsHeldFramesBeforeEncoderSwapPromotesTheirSource() {
        val scheduler = TestCoroutineScheduler()
        val swap = EncoderSwap<ByteArray>({}, {}, { scheduler.currentTime })
        val old = byteArrayOf(1, 2)
        val resized = byteArrayOf(1, 3)
        swap.set(old)
        val subject = newPublisher({ scheduler.currentTime }, StandardTestDispatcher(scheduler)) { swap.current }
        val idr = EncodedUnit(byteArrayOf(0, 0, 0, 1, 0x65, 1), 2L, true)
        try {
            subject.start()
            scheduler.runCurrent()
            subject.video(idr, old)
            swap.begin(resized)
            swap.output(resized, 2L, true) {
                assertTrue(swap.current === old)
                subject.video(idr, resized)
            }
            swap.output(old, 2L, false) { error("old encoder crossed the cut") }
            assertEquals(1L, subject.sentVideo)
            assertEquals(1L, subject.droppedOffline)
            scheduler.advanceTimeBy(3_000)
            assertTrue(sessions.last().broadcast.description.contentEquals(resized))
            subject.video(idr, resized)
            assertEquals(2L, subject.sentVideo)
        } finally {
            subject.stop()
            scheduler.advanceUntilIdle()
        }
    }

    @Test fun absentAvc1EncoderKeepsAudioLiveIncludingAcrossStallSwitch() {
        val scheduler = TestCoroutineScheduler()
        val initial = byteArrayOf(1, 2)
        var config: ByteArray? = initial
        val subject = newPublisher({ scheduler.currentTime }, StandardTestDispatcher(scheduler), audio = true) { config }
        val unit = EncodedUnit(byteArrayOf(1), 1L, true)
        try {
            subject.start()
            scheduler.runCurrent()
            val first = sessions.single()
            config = null
            scheduler.advanceTimeBy(3_000)
            assertEquals(1, sessions.size)
            subject.audio(unit)
            assertEquals(1L, subject.sentAudio)
            first.noReplies = true
            scheduler.advanceTimeBy(StallPolicy.SWITCH_MS + 1_000)
            assertEquals(1L, subject.stallSwitches)
            assertTrue(sessions.last().broadcast.description.contentEquals(initial))
            subject.audio(unit)
            assertEquals(2L, subject.sentAudio)
            assertEquals(0L, subject.redials)
        } finally {
            subject.stop()
            scheduler.advanceUntilIdle()
        }
    }

    @Test fun aSilentStatsResultThatReturnsAfterRetirementCannotPoisonTheNewLeg() {
        val scheduler = TestCoroutineScheduler()
        val subject = newPublisher({ scheduler.currentTime }, StandardTestDispatcher(scheduler))
        try {
            subject.start()
            scheduler.runCurrent()
            val first = sessions.single().apply { noReplies = true }
            var retiredInStats = false
            first.beforeStats = {
                // First watcher sample at 100 ms, then the 300 ms silence verdict at 400 ms.
                if (scheduler.currentTime == 400L) {
                    retiredInStats = true
                    subject.networkLost()
                    subject.networkChanged()
                    // The synchronous stats call now returns the retired leg's SILENT sample.
                }
            }
            scheduler.advanceTimeBy(400)
            scheduler.runCurrent()
            assertTrue(retiredInStats)
            assertEquals(2, sessions.size)
            assertTrue(latest?.leg is LegState.Live)

            subject.video(EncodedUnit(byteArrayOf(1), 1L, true))
            assertEquals("the new leg starts with healthy accounting", 1L, subject.sentVideo)
            assertEquals(0L, subject.unconfirmedVideo)
        } finally {
            subject.stop()
            scheduler.advanceUntilIdle()
        }
    }

    @Test fun aSuccessfulWriteThatReturnsAfterRetirementIsNotCreditedToTheNewLeg() {
        firstLeg()
        sessions[0].broadcast.video.write = { replaceLeg() }
        publisher.video(EncodedUnit(byteArrayOf(1), 1L, true))
        assertEquals(0L, publisher.sentVideo)
        assertEquals(1L, publisher.unconfirmedVideo)

        publisher.video(EncodedUnit(byteArrayOf(2), 2L, true))
        assertEquals(1L, publisher.sentVideo)
        assertEquals(1L, publisher.unconfirmedVideo)
    }

    @Test fun aSwitchPublishesTheNewKeyframeGateAndProducerBeforeTheOldBroadcastFinishes() {
        firstLeg()
        val first = sessions[0]
        val writes = CopyOnWriteArrayList<String>()
        first.broadcast.video.write = { writes += "old" }
        publisher.video(EncodedUnit(byteArrayOf(1), 1L, true))
        first.broadcast.onFinish = {
            sessions[1].broadcast.video.write = { writes += "new" }
            publisher.video(EncodedUnit(byteArrayOf(2), 2L, false))
            publisher.video(EncodedUnit(byteArrayOf(3), 3L, true))
        }
        first.noReplies = true
        await("a stall switch") { engine.of("lease-2").isNotEmpty() }
        assertEquals(1L, publisher.stallSwitches)
        assertEquals(listOf("old", "new"), writes.toList())
        assertEquals(1L, publisher.droppedBeforeKey)
        assertEquals(0L, publisher.redials)
    }

    @Test fun aWarmLeaseThatReturnsAfterAckRecoveryIsReleasedWithoutADial() {
        firstLeg()
        val acquiring = CountDownLatch(1)
        val finishAcquiring = CountDownLatch(1)
        engine.beforeLeaseReply = { n ->
            if (n == 2) {
                acquiring.countDown()
                check(finishAcquiring.await(20, TimeUnit.SECONDS))
            }
        }
        val first = sessions[0]
        first.noReplies = true
        try {
            assertTrue(acquiring.await(10, TimeUnit.SECONDS))
            first.repliesResume = true
            await("the stall to recover") { publisher.stallsRecovered == 1L && latest?.stalled == false }
        } finally {
            finishAcquiring.countDown()
        }
        await("the late lease to be released") { "lease-2?generation=2" in engine.releases }
        assertEquals(listOf("lease-2?generation=2"), engine.releases.toList())
        assertEquals(1, sessions.size)
        assertEquals(0L, publisher.redials)
    }

    @Test fun aCloseReasonThatArrivesAfterTheLegWasReplacedIsDropped() {
        firstLeg()
        // The poll stays blocked, so the next read is the one that asks why the connection closed.
        sessions[0].end.completeExceptionally(IllegalStateException("closed"))
        await("the close read") { engine.of("lease-1").size == 2 }
        replaceLeg()
        engine.of("lease-1")[1].answer.complete(TAKEN_OVER)
        secondLegIsUntouched()
    }

    @Test fun aPolledEndThatArrivesAfterTheLegWasReplacedIsDropped() {
        firstLeg()
        replaceLeg()
        engine.of("lease-1")[0].answer.complete(TAKEN_OVER)
        secondLegIsUntouched()
    }

    @Test fun aReplacedLegsReceivingIsNotShownAsSending() {
        firstLeg()
        replaceLeg()
        engine.of("lease-1")[0].answer.complete(RECEIVING)
        secondLegIsUntouched()
        assertFalse("the engine never said it receives leg 2", views.any { it.sending || it.tally == "program" })
    }

    /** Leg 1's loss is applied, then its thread is held up before it closes anything; leg 2 is live when it goes on. */
    @Test fun aLateTeardownClosesItsOwnLegOnly() {
        publisher.start()
        live(dials = 1)
        val applied = CountDownLatch(1)
        val goOn = CountDownLatch(1)
        onMark = { mark ->
            if (mark.startsWith("lost:") && applied.count == 1L) { applied.countDown(); goOn.await(20, TimeUnit.SECONDS) }
        }
        try {
            sessions[0].end.completeExceptionally(IllegalStateException("closed"))
            assertTrue(applied.await(10, TimeUnit.SECONDS))
            replaceLeg()
        } finally {
            goOn.countDown()
        }
        secondLegIsUntouched()
    }

    @Test fun theLiveLegsCloseReasonStillHoldsIt() {
        firstLeg()
        sessions[0].end.completeExceptionally(IllegalStateException("closed"))
        await("the close read") { engine.of("lease-1").size == 2 }
        engine.of("lease-1")[1].answer.complete(TAKEN_OVER)
        await("the hold") { (latest?.leg as? LegState.Held)?.failure == LegFailure.PersonNeeded(PersonReason.TAKEN_OVER) }
        assertEquals(1, sessions.size)
        assertEquals(1L, publisher.redials)
    }

    @Test fun theLiveLegsPolledEndStillHoldsIt() {
        firstLeg()
        engine.of("lease-1")[0].answer.complete(TAKEN_OVER)
        await("the hold") { (latest?.leg as? LegState.Held)?.failure == LegFailure.PersonNeeded(PersonReason.TAKEN_OVER) }
    }

    @Test fun theLiveLegsPlainCloseStillRedials() {
        publisher.start()
        live(dials = 1)
        sessions[0].end.completeExceptionally(IllegalStateException("closed"))
        live(dials = 2)
        assertEquals(1L, publisher.redials)
    }

    @Test fun theLiveLegsReceivingIsStillSending() {
        firstLeg()
        engine.of("lease-1")[0].answer.complete(RECEIVING)
        await("sending") { latest?.sending == true && latest?.tally == "program" }
    }

    private companion object {
        const val SOURCE = "camera-1"
        val CLOCK: () -> Long = { System.nanoTime() / 1_000_000 }
        const val WAITING = """{"state":"waiting"}"""
        const val RECEIVING = """{"state":"receiving","receiving":{"video":true,"audio":false},"tally":"program"}"""
        const val TAKEN_OVER = """{"state":"ended","end_reason":"taken_over"}"""
    }
}
