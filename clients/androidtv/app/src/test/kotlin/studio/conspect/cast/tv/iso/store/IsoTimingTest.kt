package studio.conspect.cast.tv.iso.store

import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import studio.conspect.cast.tv.iso.camera.SensorClock
import java.io.ByteArrayOutputStream
import java.io.File

class IsoTimingTest {
    @Test fun cleanCadencePrefixIsNotTheFullIndexedTimeline() {
        val timeline = MediaTimeline()
        repeat(89) { timeline.sample(it * 1_000_000L / 30) }
        val prefix = timeline.snapshot()
        assertEquals(0L, prefix.gaps)
        assertEquals(0L, prefix.regressions)
        assertThrows(IllegalStateException::class.java) { timeline.snapshot("90") }
        assertThrows(IllegalStateException::class.java) { timeline.snapshot("88") }
        assertThrows(IllegalStateException::class.java) { timeline.snapshot("unknown") }
        assertEquals(prefix, timeline.snapshot(null)) // no public index count available
        timeline.sample(89 * 1_000_000L / 30)
        assertEquals(90L, timeline.snapshot("90").frames)
    }

    @Test fun exportAuditChecksEveryPtsEvenBeyondTheSidecarPrefix() {
        val original = List(5000) { it * 66_667L }
        val copy = original.toMutableList()
        copy[4000]++
        fun scan(values: List<Long>) = MediaTimeline().apply { values.forEach(::sample) }.snapshot()
        assertEquals(scan(original), scan(copy)) // same summary and first 32 anomalies
        val audit = PresentationAudit()
        original.forEach { audit.compare(it, it) }
        assertEquals(scan(original), audit.snapshot())
        assertEquals(66_667L, audit.minDeltaUs)
        assertEquals(66_667L, audit.maxDeltaUs)
        assertThrows(IllegalStateException::class.java) {
            val changed = PresentationAudit()
            original.indices.forEach { changed.compare(original[it], copy[it]) }
        }
    }

    @get:Rule val tmp = TemporaryFolder()
    private fun store() = IsoClipStore(tmp.root, reserveBytes = 0) { _, _ -> true }
    private val sensor = SensorClock(false, 91, 92, 2, 0, 0, 100, 110)
    private fun take(): IsoTiming {
        val clips = store()
        val r = clips.reserve(false, 1)
        r.file.writeText("original")
        val clip = clips.publish(r.id, IsoClipStore.Status.COMPLETE)!!
        val media = MediaTimeline().apply { sample(0); sample(33_333); sample(120_000) }.snapshot()
        return IsoTiming(clip.id, "camera-1", 30, sensor.summary(), media).also { clips.saveTiming(clip, it) }
    }

    @Test fun changingBothClockOriginsCannotChangeThePersistedSummary() {
        val other = sensor.copy(realtime = true, firstNs = 1_000_091, lastNs = 1_000_092,
            startElapsedNs = 9_000_100, stopElapsedNs = 9_000_110)
        assertEquals(sensor.summary(), other.summary())
        val stored = store().timing(take().clipId)!!.sensor
        assertEquals(1L, stored.spanNs)
        assertEquals(10L, stored.workerDurationNs)
    }

    @Test fun survivesRestartWithoutExportAndDeletesWithMedia() {
        val original = take()
        val clips = store()
        val id = original.clipId
        assertEquals(original, clips.timing(id))
        assertEquals("DEVICE_UNSYNCHRONISED", original.quality)
        val out = ByteArrayOutputStream()
        clips.export(id, out)
        assertEquals("original", out.toString())
        val dir = clips.playbackFile(id).parentFile!!
        assertTrue(clips.delete(id))
        assertFalse(dir.exists())
        assertNull(clips.timing(id))
    }

    @Test fun mismatchedTruncatedAndCorruptRecordsAreUnavailableWithoutLosingVideo() {
        val a = take(); val b = take(); val clips = store()
        fun sidecar(t: IsoTiming) = File(clips.playbackFile(t.clipId).parentFile, "timing.v1")
        val file = sidecar(a)
        val bytes = file.readBytes()
        file.writeBytes(sidecar(b).readBytes())
        assertNull(clips.timing(a.clipId))
        file.writeBytes(bytes.copyOf(10))
        assertNull(clips.timing(a.clipId))
        file.writeBytes(bytes.clone().also { it[80] = (it[80].toInt() xor 2).toByte() })
        assertNull(clips.timing(a.clipId))
        file.writeBytes(bytes)
        clips.playbackFile(a.clipId).appendText("change")
        assertNull(clips.timing(a.clipId))
        assertEquals(2, clips.list().size)
    }

    @Test fun synthetic90kHzVectorsUseRelativePtsNotSensorAssociation() {
        // Convert each synthetic tick independently to extractor-like integer microseconds.
        fun segment(vararg ticks: Long): MediaClock {
            val timeline = MediaTimeline()
            ticks.forEach { timeline.sample((it * 1_000_000L + 45_000L) / 90_000L) }
            val media = timeline.snapshot()
            assertEquals(ticks.size.toLong(), media.frames)
            val timing = IsoTiming("synthetic", "local", 30, sensor.summary(), media)
            assertEquals("DEVICE_UNSYNCHRONISED", timing.quality)
            return media
        }
        assertTrue(segment(0, 3000, 6000).breaks.isEmpty())
        assertEquals(listOf(PtsBreak(2, 66_667)), segment(0, 3000, 9000).breaks)
        assertEquals(listOf(PtsBreak(2, 0)), segment(0, 3000, 3000, 6000).breaks)
        // Without decode-order evidence these are signed deltas, not diagnoses.
        assertEquals(listOf(PtsBreak(1, 66_667), PtsBreak(2, -33_334), PtsBreak(3, 66_667)),
            segment(0, 6000, 3000, 9000).breaks)
        assertEquals(listOf(PtsBreak(2, -33_333)), segment(0, 3000, 0).breaks)
        // Android never resumes the same file after reopening the camera.
        assertEquals(33_333L, segment(0, 3000).lastUs)
        assertTrue(segment(0).breaks.isEmpty())
    }

    @Test fun flagsTimestampDiscontinuitiesWithoutTreatingSensorTimeAsMediaTime() {
        val timeline = MediaTimeline()
        listOf(500L, 50_500, 100_501, 80_000, 80_000, 113_333).forEach(timeline::sample)
        val media = timeline.snapshot()
        assertEquals(6L, media.frames)
        assertEquals(1L, media.gaps)
        assertEquals(2L, media.regressions)
        assertEquals(listOf(2L, 3L, 4L), media.breaks.map { it.sampleIndex })
        assertEquals(-20_501L, media.breaks[1].deltaUs)
        repeat(1000) { timeline.sample(0) }
        assertEquals(32, timeline.snapshot().breaks.size)
        assertEquals(1002L, timeline.snapshot().regressions)
    }
}
