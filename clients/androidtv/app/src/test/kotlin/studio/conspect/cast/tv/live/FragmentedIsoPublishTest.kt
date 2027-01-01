package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import studio.conspect.cast.tv.iso.completeIsoContainer
import studio.conspect.cast.tv.iso.fragmentedHeaderSpansUs
import studio.conspect.cast.tv.iso.fragmentedSpansOk
import studio.conspect.cast.tv.iso.store.FragmentedIsoWriter
import studio.conspect.cast.tv.iso.store.FragmentedIsoWriter.Codec
import studio.conspect.cast.tv.iso.store.FragmentedIsoWriter.TrackSpec
import studio.conspect.cast.tv.iso.store.IsoClipStore
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.RandomAccessFile

/**
 * Lead, run 51873903508: every live ISO take with the fragmented writer ended as `incomplete.mp4`, on a clean stop and
 * after a kill, while the app said it was recording. The writer left "unknown" (0) durations in mvhd/tkhd/mdhd;
 * Android's MediaExtractor reports that as 0 and the store's check quarantined the take. These tests run the writer's
 * real output through the same store publish / recover path with the header-span part of the real check, on the JVM
 * (no ffmpeg needed, so they run in the CI unit job too).
 */
class FragmentedIsoPublishTest {
    @get:Rule val temp = TemporaryFolder()

    private val sps = byteArrayOf(0x67, 0x42, 0xc0.toByte(), 0x1e, 0xd9.toByte(), 0x01, 0x40, 0x16, 0xe8.toByte())
    private val pps = byteArrayOf(0x68, 0xce.toByte(), 0x3c, 0x80.toByte())

    /** [seconds] of 30 fps AVC (a key every second) and 48 kHz AAC (1024-sample units). */
    private fun write(file: File, seconds: Int, close: Boolean = true): FragmentedIsoWriter {
        val w = FragmentedIsoWriter(file, listOf(
            TrackSpec(Codec.Avc(FragmentedIsoWriter.avcC(sps, pps)), 90_000, 1280, 720),
            TrackSpec(Codec.Aac(byteArrayOf(0x11, 0x88.toByte()), 48_000, 1, 128_000), 48_000)),
            captureStartUnixMs = 1, sync = {})
        var v = 0; var a = 0
        val vEnd = seconds * 30; val aEnd = seconds * 48_000 / 1024
        while (v < vEnd || a < aEnd) {
            val vUs = v * 1_000_000L / 30; val aUs = a * 1024L * 1_000_000 / 48_000
            if (a >= aEnd || (v < vEnd && vUs <= aUs)) {
                val nal = ByteArray(200) { (it + v).toByte() }.also { it[0] = if (v % 30 == 0) 0x65 else 0x41 }
                w.add(0, FragmentedIsoWriter.lengthPrefixed(listOf(nal)) { true }, vUs, v % 30 == 0); v++
            } else { w.add(1, ByteArray(150) { (it + a).toByte() }, aUs, true); a++ }
        }
        if (close) w.close()
        return w
    }

    /** The JVM half of IsoClipProbe.inspectForPublication: whole boxes, index + media, real spans in the header. */
    private fun check(f: File): Boolean = RandomAccessFile(f, "r").use { completeIsoContainer(it.channel) && fragmentedSpansOk(it.channel) }

    @Test fun scanBudgetNeverTruncatesAValidTake() {
        val file = temp.newFile("budget.mp4")
        write(file, 4)
        val original = file.readBytes()
        assertNull(studio.conspect.cast.tv.iso.store.IsoFragments.truncateToFragments(file, maxBoxes = 4))
        org.junit.Assert.assertArrayEquals(original, file.readBytes())
    }

    @Test fun longLiveTakesSurviveBothPublicationAndRecovery() {
        // A keyframe per second gives a moof and an mdat per second, beyond the old 4096-box ceiling.
        val store = IsoClipStore(temp.root) { file, _ -> check(file) }
        for (clean in listOf(true, false)) {
            val take = store.reserve(false, 10)
            val writer = FragmentedIsoWriter(take.file, listOf(
                TrackSpec(Codec.Avc(FragmentedIsoWriter.avcC(sps, pps)), 90_000, 1280, 720)),
                captureStartUnixMs = 1, sync = {})
            val key = FragmentedIsoWriter.lengthPrefixed(listOf(byteArrayOf(0x65, 1, 2))) { true }
            repeat(2_100) { writer.add(0, key, it * 1_000_000L, true) }
            if (clean) writer.close()
            val clip = if (clean) store.publish(take.id) else store.recover().singleOrNull()
            assertEquals(take.id, clip?.id)
            assertEquals(if (clean) IsoClipStore.Status.COMPLETE else IsoClipStore.Status.RECOVERED, clip?.status)
            assertTrue(store.incompleteIds().isEmpty())
        }
    }

    @Test fun aCleanTakeCarriesItsRealSpanInTheHeader() {
        val f = temp.newFile("take.mp4")
        write(f, 10)
        val spans = RandomAccessFile(f, "r").use { fragmentedHeaderSpansUs(it.channel) }
        assertNotNull(spans)
        // Both tracks about 10 s in the header that MediaExtractor reads (was 0: the bug).
        for ((_, us) in spans!!) assertTrue("span $us", us in 9_900_000L..10_100_000L)
        assertTrue(check(f))
    }

    @Test fun aCleanTakePublishesAsCompleteThroughTheStore() {
        val store = IsoClipStore(temp.root) { file, _ -> check(file) }
        val take = store.reserve(true, 10)
        write(take.file, 12)
        val clip = store.publish(take.id, IsoClipStore.Status.COMPLETE)
        assertNotNull("a clean live take must publish, never end as incomplete.mp4", clip)
        assertEquals(IsoClipStore.Status.COMPLETE, clip!!.status)
        assertTrue(store.incompleteIds().isEmpty())
    }

    @Test fun aKilledTakeIsRecoveredWithItsSpanAndLosesAtMostTheOpenFragment() {
        val store = IsoClipStore(temp.root) { file, _ -> check(file) }
        val take = store.reserve(true, 10)
        write(take.file, 20, close = false) // no close: what a SIGKILL leaves (plus a torn tail)
        RandomAccessFile(take.file, "rw").use { it.setLength(it.length() - 777) }
        val recovered = IsoClipStore(temp.root) { file, _ -> check(file) }.recover().single()
        assertEquals(IsoClipStore.Status.RECOVERED, recovered.status)
        val file = IsoClipStore(temp.root) { _, _ -> true }.playbackFile(recovered.id)
        val spans = RandomAccessFile(file, "r").use { fragmentedHeaderSpansUs(it.channel) }!!
        // Written 20 s; the open fragment (<= 1 s) and the torn one may go: at most 2 s lost.
        for ((_, us) in spans) assertTrue("kept $us", us >= 18_000_000L)
    }

    @Test fun aTakeThatFailsTheCheckKeepsEveryByteAndCanBeExported() {
        val store = IsoClipStore(temp.root) { _, _ -> false }
        val take = store.reserve(true, 10)
        write(take.file, 3)
        val size = take.file.length()
        assertNull(store.publish(take.id, IsoClipStore.Status.COMPLETE))
        assertEquals(size, store.needsRepairBytes(take.id))
        val out = ByteArrayOutputStream()
        assertEquals(size, store.exportNeedsRepair(take.id) { out })
        assertEquals(size, out.size().toLong())
        assertTrue(store.delete(take.id))
        var opened = false
        org.junit.Assert.assertThrows(java.io.IOException::class.java) {
            store.exportNeedsRepair(take.id) { opened = true; out }
        }
        assertTrue("Missing repair source must not truncate the destination", !opened)
    }

    @Test fun headerSpansOfZeroAreRejected() {
        // The pre-fix writer output: real fragments, 0 in every header duration.
        val f = temp.newFile("zero.mp4")
        write(f, 4)
        RandomAccessFile(f, "rw").use { raf ->
            val d = studio.conspect.cast.tv.iso.store.IsoFragments.durations(raf.channel)!!
            for (t in d.tracks) { raf.seek(t.mdhdDurationAt); if (t.mdhdV1) raf.writeLong(0) else raf.writeInt(0) }
        }
        assertTrue(!check(f))
    }
}
