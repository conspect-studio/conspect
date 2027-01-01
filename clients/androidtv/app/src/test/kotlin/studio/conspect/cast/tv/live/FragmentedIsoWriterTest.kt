package studio.conspect.cast.tv.live

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Test
import studio.conspect.cast.tv.iso.store.FragmentedIsoWriter
import studio.conspect.cast.tv.iso.store.FragmentedIsoWriter.Codec
import studio.conspect.cast.tv.iso.store.FragmentedIsoWriter.TrackSpec
import studio.conspect.cast.tv.iso.store.IsoFragments
import java.io.File
import java.io.RandomAccessFile
import java.nio.ByteBuffer
import java.nio.file.Files
import java.util.concurrent.TimeUnit
import kotlin.random.Random

/**
 * #1070 (lead): the ISO must survive an abrupt end. Real H.264/AAC from ffmpeg go through the writer; ffprobe and a
 * strict ffmpeg decode judge the file, whole and after a cut at a random byte (a SIGKILL or a flat battery leaves
 * exactly a prefix: nothing is rewritten). Android CI installs ffmpeg and ffprobe; local runs without either tool skip
 * these checks. The emulator round checks the device's own file with inspect_iso.
 */
class FragmentedIsoWriterTest {
    private fun tool(name: String) = listOf("/usr/bin/$name", "/usr/local/bin/$name", "/opt/homebrew/bin/$name")
        .map(::File).firstOrNull { it.canExecute() }
    private val ffmpeg = tool("ffmpeg")
    private val ffprobe = tool("ffprobe")

    private fun run(vararg cmd: String): String {
        val p = ProcessBuilder(*cmd).redirectErrorStream(true).start()
        val out = p.inputStream.bufferedReader().readText()
        check(p.waitFor(120, TimeUnit.SECONDS)) { "timeout" }
        check(p.exitValue() == 0) { "${cmd.first()} exited ${p.exitValue()}: ${out.takeLast(400)}" }
        return out
    }

    private class Media(val sps: ByteArray, val pps: ByteArray, val frames: List<Pair<ByteArray, Boolean>>, val aacFrames: List<ByteArray>, val asc: ByteArray)

    private fun media(dir: File, seconds: Int, hevc: Boolean = false): Media {
        val v = File(dir, "v.264"); val a = File(dir, "a.aac")
        run(ffmpeg!!.path, "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30", "-t", "$seconds",
            "-c:v", "libx264", "-profile:v", "baseline", "-g", "30", "-bf", "0", "-pix_fmt", "yuv420p", "-f", "h264", v.path)
        run(ffmpeg.path, "-v", "error", "-y", "-f", "lavfi", "-i", "sine=f=440:r=48000", "-t", "$seconds", "-ac", "1",
            "-c:a", "aac", "-b:a", "128k", "-f", "adts", a.path)
        val nals = FragmentedIsoWriter.annexB(ByteBuffer.wrap(v.readBytes()))
        val sps = nals.first { (it[0].toInt() and 0x1f) == 7 }
        val pps = nals.first { (it[0].toInt() and 0x1f) == 8 }
        val frames = ArrayList<Pair<ByteArray, Boolean>>()
        var au = ArrayList<ByteArray>(); var key = false
        fun flush() {
            if (au.isEmpty()) return
            frames += FragmentedIsoWriter.lengthPrefixed(au) { true } to key
            au = ArrayList(); key = false
        }
        for (n in nals) {
            val t = n[0].toInt() and 0x1f
            if (t == 7 || t == 8 || t == 9 || t == 6) continue
            if ((t == 1 || t == 5) && (n[1].toInt() and 0x80) != 0) flush()
            if (t == 5) key = true
            au += n
        }
        flush()
        val adts = a.readBytes()
        val aac = ArrayList<ByteArray>()
        var i = 0
        var asc = byteArrayOf()
        while (i + 7 <= adts.size) {
            val len = ((adts[i + 3].toInt() and 3) shl 11) or ((adts[i + 4].toInt() and 0xff) shl 3) or ((adts[i + 5].toInt() and 0xff) shr 5)
            val hdr = if (adts[i + 1].toInt() and 1 == 0) 9 else 7
            if (asc.isEmpty()) {
                val prof = ((adts[i + 2].toInt() and 0xff) shr 6) + 1
                val sfi = ((adts[i + 2].toInt() and 0xff) shr 2) and 0xf
                val ch = ((adts[i + 2].toInt() and 1) shl 2) or ((adts[i + 3].toInt() and 0xff) shr 6)
                asc = byteArrayOf(((prof shl 3) or (sfi shr 1)).toByte(), (((sfi and 1) shl 7) or (ch shl 3)).toByte())
            }
            aac += adts.copyOfRange(i + hdr, i + len)
            i += len
        }
        return Media(sps, pps, frames, aac, asc)
    }

    private fun write(file: File, m: Media, largeAbove: Long = 0xffffffffL - 16, syncs: MutableList<Long>? = null): FragmentedIsoWriter {
        val w = FragmentedIsoWriter(file, listOf(
            TrackSpec(Codec.Avc(FragmentedIsoWriter.avcC(m.sps, m.pps)), 90_000, 320, 180),
            TrackSpec(Codec.Aac(m.asc, 48_000, 1, 128_000), 48_000)),
            captureStartUnixMs = 1_766_700_000_000, sync = { syncs?.add(file.length()); it.fd.sync() }, largeMdatAbove = largeAbove)
        // Interleaved as the encoders deliver: by time.
        var vi = 0; var ai = 0
        while (vi < m.frames.size || ai < m.aacFrames.size) {
            val vUs = vi * 1_000_000L / 30; val aUs = ai * 1024L * 1_000_000 / 48_000
            if (ai >= m.aacFrames.size || (vi < m.frames.size && vUs <= aUs)) { w.add(0, m.frames[vi].first, 5_000_000 + vUs, m.frames[vi].second); vi++ }
            else { w.add(1, m.aacFrames[ai], 5_000_000 + aUs, true); ai++ }
        }
        return w
    }

    private fun probe(file: File): Map<String, String> {
        val out = run(ffprobe!!.path, "-v", "error", "-count_frames", "-show_entries", "stream=codec_type,nb_read_frames:format=duration",
            "-of", "flat", file.path)
        return out.lines().filter { '=' in it }.associate { it.substringBefore('=') to it.substringAfter('=').trim('"') }
    }

    /** Strict decode, and nothing at all on stderr (ffmpeg -v warning: "Invalid mvhd time scale" and the like). */
    private fun strictDecode(file: File) {
        val out = run(ffmpeg!!.path, "-v", "warning", "-xerror", "-i", file.path, "-f", "null", "-")
        assertEquals("", out.trim())
    }

    private fun videoPts(file: File): List<Double> = run(ffprobe!!.path, "-v", "error", "-select_streams", "v:0",
        "-show_entries", "frame=pts_time", "-of", "csv=p=0", file.path).lines().mapNotNull { it.trim().toDoubleOrNull() }

    /**
     * Run 51890651300: sound began 392 / 585 ms after the picture. The mic's encoded audio reaches the writer before
     * the camera's first keyframe does; audio from the keyframe's time on must be kept, not refused.
     */
    @Test fun audioThatArrivesBeforeTheFirstKeyframeIsKeptFromTheKeyframeOn() {
        assumeTrue(ffmpeg != null && ffprobe != null)
        val dir = Files.createTempDirectory("fiso").toFile()
        try {
            val m = media(dir, 3)
            val f = File(dir, "early.mp4")
            val w = FragmentedIsoWriter(f, listOf(
                TrackSpec(Codec.Avc(FragmentedIsoWriter.avcC(m.sps, m.pps)), 90_000, 320, 180),
                TrackSpec(Codec.Aac(m.asc, 48_000, 1, 128_000), 48_000)), captureStartUnixMs = 1_766_700_000_000)
            val aUs = { i: Int -> 4_800_000 + i * 1024L * 1_000_000 / 48_000 }
            // 400 ms of audio first: 200 ms before the keyframe (5.0 s) and 200 ms after it, then the picture.
            var ai = 0
            while (aUs(ai) < 5_200_000) { assertTrue(w.add(1, m.aacFrames[ai], aUs(ai), true)); ai++ }
            for ((vi, fr) in m.frames.withIndex()) {
                w.add(0, fr.first, 5_000_000 + vi * 1_000_000L / 30, fr.second)
                while (ai < m.aacFrames.size && aUs(ai) <= 5_000_000 + vi * 1_000_000L / 30) { w.add(1, m.aacFrames[ai], aUs(ai), true); ai++ }
            }
            w.close()
            strictDecode(f)
            val first = run(ffprobe!!.path, "-v", "error", "-select_streams", "a:0", "-show_entries", "packet=pts_time",
                "-of", "csv=p=0", f.path).lines().mapNotNull { it.trim().toDoubleOrNull() }.first()
            // The first audio packet sits within one AAC frame (21.3 ms) of the picture's start.
            assertTrue("audio starts at $first s", first in 0.0..0.0214)
        } finally { dir.deleteRecursively() }
    }

    @Test fun aCleanTakeIsCompleteFrameExactAndDecodesStrictly() {
        assumeTrue(ffmpeg != null && ffprobe != null)
        val dir = Files.createTempDirectory("fiso").toFile()
        try {
            val m = media(dir, 10)
            val f = File(dir, "take.mp4")
            val syncs = ArrayList<Long>()
            write(f, m, syncs = syncs).close()
            strictDecode(f)
            val p = probe(f)
            assertEquals(m.frames.size.toString(), p["streams.stream.0.nb_read_frames"])
            assertEquals(m.aacFrames.size.toString(), p["streams.stream.1.nb_read_frames"])
            val pts = videoPts(f)
            val gaps = pts.zipWithNext { a, b -> b - a }
            assertTrue("no picture gap over 100 ms: ${gaps.maxOrNull()}", gaps.all { it in 0.0..0.1 })
            // One fsync after the header and one per ~1 s fragment.
            assertTrue("fragments fsynced: ${syncs.size}", syncs.size in 10..13)
            assertNull("a clean file needs no repair", IsoFragments.truncateToFragments(f)?.takeIf { it.cutBytes > 0 })
        } finally { dir.deleteRecursively() }
    }

    @Test fun aKillAtAnyPointLeavesAPlayablePrefixWithinTwoSeconds() {
        assumeTrue(ffmpeg != null && ffprobe != null)
        val dir = Files.createTempDirectory("fiso").toFile()
        try {
            val m = media(dir, 12)
            val whole = File(dir, "whole.mp4")
            val syncs = ArrayList<Long>()
            write(whole, m, syncs = syncs).close()
            val bytes = whole.readBytes()
            val rnd = Random(1070)
            repeat(6) { n ->
                // Battery death: everything after the last fsync is gone, plus a torn partial write past it.
                val synced = syncs.filter { it > syncs.first() }.let { it[rnd.nextInt(it.size)] }
                // Never complete the next fragment, even when a different encoder makes it smaller.
                val next = syncs.firstOrNull { it > synced } ?: bytes.size.toLong()
                val torn = if (next == synced) synced else rnd.nextLong(synced, next)
                val f = File(dir, "kill-$n.mp4")
                f.writeBytes(bytes.copyOf(torn.toInt()))
                val repair = IsoFragments.truncateToFragments(f); assertNotNull(repair); repair!!
                assertEquals(synced, repair.keptBytes)
                strictDecode(f)
                val dur = probe(f)["format.duration"]!!.toDouble()
                // The kill time is the torn byte's media time; the kept file reaches to within 2 s of it.
                val killedAtS = m.frames.size / 30.0 * torn / bytes.size
                assertTrue("kept ${dur}s of ~${killedAtS}s", dur > 0 && killedAtS - dur < 2.0 + 0.5)
                val gaps = videoPts(f).zipWithNext { a, b -> b - a }
                assertTrue(gaps.all { it in 0.0..0.1 })
            }
        } finally { dir.deleteRecursively() }
    }

    @Test fun aTornHeaderIsNotPublishable() {
        val dir = Files.createTempDirectory("fiso").toFile()
        try {
            val f = File(dir, "h.mp4")
            f.writeBytes(byteArrayOf(0, 0, 0, 24, 'f'.code.toByte(), 't'.code.toByte(), 'y'.code.toByte(), 'p'.code.toByte(), 1, 2))
            assertNull(IsoFragments.truncateToFragments(f))
            assertEquals(10L, f.length())
        } finally { dir.deleteRecursively() }
    }

    /** Over 4 GB: the 64-bit mdat size form and Long offsets (no MediaMuxer 4 GB limit). Uses a sparse-ish file. */
    @Test fun largeBoxesUseTheSixtyFourBitForm() {
        assumeTrue(ffmpeg != null && ffprobe != null)
        val dir = Files.createTempDirectory("fiso").toFile()
        try {
            val m = media(dir, 4)
            val f = File(dir, "large.mp4")
            // Every mdat in the 64-bit form (threshold 0): the same code path a >4 GiB fragment takes.
            write(f, m, largeAbove = 0).close()
            strictDecode(f)
            assertEquals(m.frames.size.toString(), probe(f)["streams.stream.0.nb_read_frames"])
            RandomAccessFile(f, "r").use { raf ->
                val layout = IsoFragments.scan(raf.channel)
                assertTrue(layout.boxes.filter { it.type == FragmentedIsoWriter.MDAT }.all { it.header == 16 })
            }
        } finally { dir.deleteRecursively() }
    }

    /** The scan reads a box beyond 4 GiB by its 64-bit size (a file over 4 GB, sparse on disk). */
    @Test fun theScanCrossesFourGigabytes() {
        val dir = Files.createTempDirectory("fiso").toFile()
        try {
            val f = File(dir, "big.mp4")
            RandomAccessFile(f, "rw").use { raf ->
                val big = 5L * 1024 * 1024 * 1024
                fun hdr(type: String, size: Long) = ByteBuffer.allocate(16).apply {
                    putInt(1); put(type.toByteArray()); putLong(size); flip()
                }
                raf.channel.write(ByteBuffer.wrap(byteArrayOf(0, 0, 0, 8) + "moov".toByteArray()), 0)
                raf.channel.write(ByteBuffer.wrap(byteArrayOf(0, 0, 0, 8) + "moof".toByteArray()), 8)
                raf.channel.write(hdr("mdat", big), 16)
                raf.setLength(16 + big)
                val l = IsoFragments.scan(raf.channel)
                assertEquals(16 + big, l.wholeEnd)
                assertEquals(big, l.boxes.last().size)
            }
        } finally { dir.deleteRecursively() }
    }

    @Test fun fragmentOffsetsSizesAndFlagsDoNotCountAsAudioTicks() {
        val dir = Files.createTempDirectory("fiso").toFile()
        try {
            for (count in listOf(1, 3)) {
                val file = File(dir, "$count.mp4")
                val writer = FragmentedIsoWriter(file, listOf(
                    TrackSpec(Codec.Aac(byteArrayOf(0x11, 0x88.toByte()), 48_000, 1, 128_000), 48_000)),
                    captureStartUnixMs = 0)
                repeat(count) { i ->
                    // Round up to whole microseconds so the writer's floor conversion preserves the intended tick.
                    val ptsUs = (i * 1024L * 1_000_000 + 47_999) / 48_000
                    assertTrue(writer.add(0, ByteArray(17 + i), ptsUs, true))
                }
                writer.close()
                RandomAccessFile(file, "r").use { f ->
                    assertEquals(mapOf(1 to count * 1024L), IsoFragments.durations(f.channel)!!.endTicks)
                }
            }
        } finally { dir.deleteRecursively() }
    }

    @Test fun samplesGoingBackwardsAreRefusedAndCounted() {
        val dir = Files.createTempDirectory("fiso").toFile()
        try {
            val w = FragmentedIsoWriter(File(dir, "r.mp4"), listOf(TrackSpec(Codec.Aac(byteArrayOf(0x11, 0x88.toByte()), 48_000, 1, 128_000), 48_000)),
                captureStartUnixMs = 0)
            assertTrue(w.add(0, byteArrayOf(1), 1_000, true))
            assertTrue(!w.add(0, byteArrayOf(2), 1_000, true))
            assertTrue(!w.add(0, byteArrayOf(3), 500, true))
            assertEquals(2, w.regressions)
            w.close()
        } finally { dir.deleteRecursively() }
    }

    @Test fun audioCutsPreserveSlowPicturesAndDoNotStretchTheLastPictureAcrossAnOutage() {
        val file = Files.createTempFile("slow-camera", ".mp4").toFile()
        try {
            val writer = FragmentedIsoWriter(file, listOf(
                TrackSpec(Codec.Avc(byteArrayOf(1, 2, 3, 4)), 90_000, 320, 180),
                TrackSpec(Codec.Aac(byteArrayOf(0x11, 0x88.toByte()), 48_000, 1, 128_000), 48_000)),
                fragmentUs = 300_000, captureStartUnixMs = 0, sync = {})
            assertTrue(writer.add(0, byteArrayOf(1), 0, true))
            for (i in 1..300) {
                assertTrue(writer.add(1, byteArrayOf(2), i * 20_000L, true))
                if (i in 10..105 && i % 5 == 0) {
                    assertTrue(writer.add(0, byteArrayOf(1), i * 20_000L - 100_000, false))
                }
            }
            assertTrue(writer.fragments >= 19)
            assertTrue(!writer.pictureGap)
            assertTrue(writer.add(0, byteArrayOf(1), 6_000_000, true))
            assertTrue(writer.pictureGap)
            writer.close()
            RandomAccessFile(file, "r").use { raf ->
                val layout = IsoFragments.scan(raf.channel)
                val starts = mutableListOf<Long>()
                for (box in layout.boxes.filter { it.type == 0x6d6f6f66 }) {
                    raf.seek(box.offset + 8)
                    val end = box.offset + box.size
                    while (raf.filePointer < end) {
                        val next = raf.filePointer + raf.readInt()
                        if (raf.readInt() == 0x74726166) { // traf: tfhd, tfdt and trun
                            raf.skipBytes(12)
                            if (raf.readInt() == 1) {
                                raf.skipBytes(12)
                                var pts = raf.readLong()
                                raf.skipBytes(12)
                                val count = raf.readInt()
                                raf.skipBytes(4)
                                repeat(count) {
                                    starts += pts
                                    val duration = raf.readInt()
                                    if (pts < 540_000L) assertEquals(9_000, duration)
                                    raf.skipBytes(4)
                                    assertEquals(if (pts == 0L || pts == 540_000L) 0x02000000 else 0x01010000, raf.readInt())
                                    pts += duration
                                }
                            }
                        }
                        raf.seek(next)
                    }
                }
                assertEquals((0..20).map { it * 9_000L } + 540_000L, starts)
            }
        } finally { file.delete() }
    }

    @Test fun longVideoKeyframeGapDurablyFragmentsBoundedAudioAndRestartsOnKeyframe() {
        val dir = Files.createTempDirectory("fiso-outage").toFile()
        try {
            val file = File(dir, "outage.mp4")
            val syncs = ArrayList<Long>()
            val writer = FragmentedIsoWriter(file, listOf(
                TrackSpec(Codec.Avc(byteArrayOf(1, 2, 3, 4)), 90_000, 320, 180),
                TrackSpec(Codec.Aac(byteArrayOf(0x11, 0x88.toByte()), 48_000, 1, 128_000), 48_000)),
                fragmentUs = 100_000, captureStartUnixMs = 0,
                sync = { syncs += file.length(); it.fd.sync() })

            // Audio leads by half a second. Sparse sync frames must not remove dependent pictures.
            assertTrue(writer.add(0, byteArrayOf(0x65), 0, key = true))
            for (i in 1..50) assertTrue(writer.add(1, byteArrayOf(1), i * 10_000L, key = true))
            for (i in 1..600) {
                val ptsUs = i * 10_000L
                if (i <= 550) assertTrue(writer.add(1, byteArrayOf(i.toByte()), ptsUs + 500_000, key = true))
                assertTrue("lost picture $i", writer.add(0, byteArrayOf(0x41), ptsUs, key = false))
            }
            // A recovery keyframe is accepted and starts video again; following P-frame belongs to the new GOP.
            assertTrue(writer.add(0, byteArrayOf(0x65), 6_010_000, key = true))
            assertTrue(writer.add(0, byteArrayOf(0x41), 6_020_000, key = false))
            writer.close()

            RandomAccessFile(file, "r").use { raf ->
                val layout = IsoFragments.scan(raf.channel)
                assertEquals("header plus moof/mdat pairs", 2 + writer.fragments * 2, layout.boxes.size)
                assertTrue("audio outage caused periodic durable writes", syncs.size >= 50)
                val durations = IsoFragments.durations(raf.channel)!!
                assertTrue("audio persisted through the outage", durations.trackUs()[2]!! >= 6_000_000L)
                assertTrue("video restarts at recovery keyframe", durations.trackUs()[1]!! >= 6_020_000L)
            }

            // A torn suffix after a fully written outage fragment is repairable to a playable prefix.
            val whole = file.readBytes()
            val torn = File(dir, "outage-torn.mp4")
            torn.writeBytes(whole.copyOf(whole.size - 3))
            val repaired = IsoFragments.truncateToFragments(torn)
            assertNotNull(repaired)
            assertTrue(repaired!!.keptBytes < whole.size)
            RandomAccessFile(torn, "r").use { raf ->
                assertEquals(raf.channel.size(), IsoFragments.lastCompleteFragmentEnd(
                    IsoFragments.scan(raf.channel), IsoFragments.hasMvex(raf.channel, IsoFragments.scan(raf.channel))))
            }
        } finally { dir.deleteRecursively() }
    }
}
