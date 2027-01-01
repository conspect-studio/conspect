package studio.conspect.cast.tv.live.moq

import android.app.Application
import android.view.Surface
import dev.moq.Moq
import kotlinx.coroutines.CompletableDeferred
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import studio.conspect.cast.tv.live.media.ReturnSurfaceSlot
import studio.conspect.cast.tv.live.session.Lease
import studio.conspect.cast.tv.live.session.LeaseSource
import uniffi.moq.MoqAnnouncedBroadcast
import uniffi.moq.MoqBroadcastConsumer
import uniffi.moq.MoqCatalog
import uniffi.moq.MoqCatalogConsumer
import uniffi.moq.MoqClient
import uniffi.moq.MoqContainer
import uniffi.moq.MoqMediaConsumer
import uniffi.moq.MoqMediaFrame
import uniffi.moq.MoqOriginConsumer
import uniffi.moq.MoqSession
import uniffi.moq.MoqSubscription
import uniffi.moq.MoqVideo
import uniffi.moq.NoHandle
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class MoqReturnRenewalTest {
    private class Media : MoqMediaConsumer(NoHandle) {
        val reading = CountDownLatch(1)
        val end = CompletableDeferred<Unit>()
        override suspend fun next(): MoqMediaFrame? { reading.countDown(); end.await(); return null }
        override fun cancel() = Unit
    }

    private class Session(private val media: Media) : MoqSession(NoHandle) {
        override fun consume(): MoqOriginConsumer = object : MoqOriginConsumer(NoHandle) {
            override fun announcedBroadcast(path: String): MoqAnnouncedBroadcast = object : MoqAnnouncedBroadcast(NoHandle) {
                override suspend fun available(): MoqBroadcastConsumer = object : MoqBroadcastConsumer(NoHandle) {
                    override suspend fun subscribeCatalog(): MoqCatalogConsumer = object : MoqCatalogConsumer(NoHandle) {
                        override suspend fun next() = CATALOG
                    }
                    override suspend fun subscribeMedia(name: String, container: MoqContainer, subscription: MoqSubscription?) = media
                }
            }
        }
        override fun shutdown() = Unit
        override fun stats(): Nothing = error("no stats")
    }

    @Test fun pendingEofRetriesOnTheOldLease() = retriesOnTheOldLease(fail = false)
    @Test fun pendingReadErrorRetriesOnTheOldLease() = retriesOnTheOldLease(fail = true)

    private fun retriesOnTheOldLease(fail: Boolean) {
        val acquired = AtomicInteger()
        val released = CopyOnWriteArrayList<String>()
        val releasedCandidate = CountDownLatch(1)
        val media = List(3) { Media() }
        val clock = { System.nanoTime() / 1_000_000 }
        val leases = object : LeaseSource {
            override fun acquire(): Lease {
                val n = acquired.incrementAndGet()
                return Lease("lease-$n", n.toLong(), "https://relay.invalid/$n", "return",
                    if (n == 1) 30_000L else 60_000L, clock() - (if (n == 1) 14_900L else 0L))
            }
            override fun release(lease: Lease) {
                released += lease.id
                if (lease.id == "lease-2") releasedCandidate.countDown()
            }
        }
        val player = MoqReturnPlayer(leases, null, MoqTls(), onState = {}, nowMs = clock, stallMs = 60_000,
            // Subscribe to video without creating a decoder: no surface is attached to this slot.
            surfaceSlot = ReturnSurfaceSlot<Surface>(), connect = { url, _ ->
                val session = Session(media[url.substringAfterLast('/').toInt() - 1])
                val client = object : MoqClient(NoHandle) { override fun cancel() = Unit }
                Moq::class.java.getDeclaredConstructor(MoqSession::class.java, MoqClient::class.java)
                    .apply { isAccessible = true }.newInstance(session, client)
            })
        try {
            player.start()
            assertTrue("initial track", media[0].reading.await(5, TimeUnit.SECONDS))
            assertTrue("first renewal track", media[1].reading.await(5, TimeUnit.SECONDS))
            if (fail) media[1].end.completeExceptionally(IllegalStateException("read failed")) else media[1].end.complete(Unit)
            assertTrue("retried renewal track", media[2].reading.await(5, TimeUnit.SECONDS))
            assertTrue("failed candidate released", releasedCandidate.await(5, TimeUnit.SECONDS))
            assertEquals(3, acquired.get())
            assertEquals(2, player.renewalAttempts)
            assertEquals(0, player.renewalCount)
            assertEquals(listOf("lease-2"), released.toList())
        } finally {
            player.stop()
        }
    }

    private companion object {
        val CATALOG = MoqCatalog(video = mapOf("video" to MoqVideo(codec = "avc1.42001f",
            description = byteArrayOf(1, 0x42, 0, 0x1f, -1, -31, 0, 1, 0x67, 1, 0, 1, 0x68),
            coded = null, displayAspect = null, bitrate = null, framerate = null, container = MoqContainer.Legacy)),
            audio = emptyMap(), display = null, rotation = null, flip = null, sections = emptyMap())
    }
}
