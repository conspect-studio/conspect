package studio.conspect.cast.tv.live.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs

/**
 * Lead (#1070, #1156): every stream comes out at its configured rate whatever the camera gives. Cameras at 30,
 * 29.97, 25, 24, 20, 17, 15 and 10 fps, with ±10 ms jitter, a 500 ms gap and slow drift against the slot clock.
 */
class FramePacerTest {
    private class Run(val outs: List<FramePacer.Out>, val pacer: FramePacer, val camera: List<Long>, val endNs: Long)

    /** Camera frames at [camFps] (times scaled by [drift]), arrival 40 ms later ±5 ms, ticks every 4 ms. */
    private fun run(camFps: Double, seconds: Int, jitterMs: Int = 10, drift: Double = 1.0, gapAtS: Double? = null,
                    seed: Long = 1): Run {
        val rnd = java.util.Random(seed)
        val period = 1e9 / camFps * drift
        val cam = ArrayList<Long>()
        var i = 0
        val start = 1_000_000_000L
        while (true) {
            val t = start + (i * period).toLong() + if (jitterMs > 0) (rnd.nextInt(2 * jitterMs * 1000 + 1) - jitterMs * 1000) * 1000L else 0
            i++
            if (t > start + seconds * 1_000_000_000L) break
            if (gapAtS != null && t - start in (gapAtS * 1e9).toLong()..((gapAtS + 0.5) * 1e9).toLong()) continue
            cam += t
        }
        cam.sort()
        val p = FramePacer(30)
        val outs = ArrayList<FramePacer.Out>()
        var next = 0
        var now = start
        val end = cam.last() + 50_000_000L  // every frame has arrived (40 ms + up to 5 ms, ticks of 4 ms); no trailing repeat is due yet
        while (now < end) {
            while (next < cam.size && cam[next] + 40_000_000L + (rnd.nextInt(10_001) - 5_000) * 1000L <= now) {
                outs += p.onFrame(next.toLong(), cam[next], now); next++
            }
            outs += p.tick(now)
            now += 4_000_000L
        }
        return Run(outs, p, cam, end)
    }

    /** The configured 30, or the camera's own rate where the lock follows it (within 0.5 %). */
    private fun checkRate(r: Run, label: String, cameraFps: Double = 30.0) {
        val want = if (abs(cameraFps - 30) <= 30 * FramePacer.SLEW) cameraFps else 30.0
        val pts = r.outs.map { it.ptsNs }
        assertTrue("$label: output times only rise", pts.zipWithNext().all { (a, b) -> b > a })
        val span = (pts.last() - pts.first()) / 1e9
        val rate = (pts.size - 1) / span
        assertTrue("$label: rate $rate", abs(rate - want) <= 30 * 300e-6 + 1.0 / span)
        val gaps = pts.zipWithNext { a, b -> b - a }
        assertTrue("$label: spacing ${gaps.min()}..${gaps.max()}", gaps.all { abs(it - 1e9 / 30) <= 1e9 / 30 * 0.021 + 1 })
        for (s in r.outs.filterIsInstance<FramePacer.Show>()) assertTrue("$label: pts near capture", abs(s.ptsNs - s.captureNs) <= 0.75e9 / 30 + 1)
    }

    @Test fun everyCameraRateComesOutAtThirty() {
        for (fps in listOf(30.0, 29.97, 25.0, 24.0, 20.0, 17.0, 15.0, 10.0)) {
            val r = run(fps, seconds = 60)
            checkRate(r, "camera $fps", fps)
            if (fps <= 25.0) assertTrue("camera $fps repeats", r.pacer.repeats > 0)
        }
    }

    @Test fun thirtyWithJitterHasNoDoublesAndLosesNoFrame() {
        for (seed in 1L..5) {
            val r = run(30.0, seconds = 120, seed = seed)
            assertEquals("seed $seed repeats", 0L, r.pacer.repeats)
            assertEquals("seed $seed superseded", 0L, r.pacer.superseded)
            val ids = r.outs.filterIsInstance<FramePacer.Show>().map { it.id }
            assertEquals("seed $seed every camera frame shown once, in order: ${ids.size} of ${r.camera.size}, first wrong ${ids.withIndex().firstOrNull { it.value != it.index.toLong() }}", true, ids == r.camera.indices.map { it.toLong() })
        }
    }

    @Test fun slowDriftIsFollowedWithoutDoublesOrLoss() {
        for (drift in listOf(1 + 100e-6, 1 - 100e-6, 1 + 150e-6)) {
            val r = run(30.0, seconds = 600, drift = drift)
            assertEquals("drift $drift repeats", 0L, r.pacer.repeats)
            assertEquals("drift $drift superseded", 0L, r.pacer.superseded)
            checkRate(r, "drift $drift", 30.0 / drift)
        }
    }

    @Test fun aHalfSecondGapIsFilledWithRepeatsAndTheRateHolds() {
        val r = run(30.0, seconds = 20, gapAtS = 10.0)
        checkRate(r, "gap")
        assertTrue("repeats ${r.pacer.repeats}", r.pacer.repeats in 14L..16L)
        assertEquals(0L, r.pacer.superseded)
    }

    /** A/V: after the pull-in, the mean picture time sits on the capture time; each one within 25 ms. */
    @Test fun pictureTimesStayOnTheCaptureTimes() {
        for (fps in listOf(30.0, 29.97, 20.0)) {
            val shows = run(fps, seconds = 120).outs.filterIsInstance<FramePacer.Show>().drop(60)
            val mean = shows.map { (it.ptsNs - it.captureNs).toDouble() }.average()
            assertTrue("camera $fps mean offset ${mean / 1e6} ms", abs(mean) <= 10e6)
        }
    }

    @Test fun aCameraFasterThanTheRateIsThinnedNotQueued() {
        val r = run(60.0, seconds = 30, jitterMs = 2)
        checkRate(r, "camera 60")
        assertTrue(r.pacer.superseded > 800)
    }

    /** Lead: the pull-in after the start (and after a switch) must hold A/V too: every picture within 40 ms. */
    @Test fun theLargestOffsetDuringPullInIsWithinTheAvLimit() {
        var worst = 0.0
        for (fps in listOf(30.0, 29.97, 25.0, 20.0, 15.0)) for (seed in 1L..5) {
            val shows = run(fps, seconds = 5, seed = seed).outs.filterIsInstance<FramePacer.Show>().take(40)
            worst = maxOf(worst, shows.maxOf { abs(it.ptsNs - it.captureNs).toDouble() })
        }
        assertTrue("worst offset during pull-in ${worst / 1e6} ms", worst <= 25e6 + 1)
    }

    /** Lead: phones that report 30 deliver 29.9 to 30.1; the lock follows them with no repeat and no loss. */
    @Test fun aCameraBetween29point9And30point1IsFollowedNotRepeated() {
        for (fps in listOf(29.9, 29.95, 30.05, 30.1)) {
            val r = run(fps, seconds = 300)
            assertEquals("camera $fps repeats", 0L, r.pacer.repeats)
            assertEquals("camera $fps superseded", 0L, r.pacer.superseded)
            checkRate(r, "camera $fps", fps)
        }
    }

    /**
     * Lead: the lock never follows a camera slowing down in dim light. 30 -> 29.7 -> 25 -> 30, 20 s each, ±10 ms
     * jitter: the output stays at 30 (repeats start once the camera leaves the 0.6 % band), no slot is missing, and
     * every camera frame is shown.
     */
    @Test fun aCameraSlowingInDimLightGetsRepeatsAndNoSlotIsMissing() {
        val rnd = java.util.Random(3)
        val cam = ArrayList<Long>()
        var t = 1_000_000_000.0
        for ((fps, secs) in listOf(30.0 to 20, 29.7 to 20, 25.0 to 20, 30.0 to 20)) {
            val end = t + secs * 1e9
            while (t < end) { cam += t.toLong() + (rnd.nextInt(20_001) - 10_000) * 1000L; t += 1e9 / fps }
        }
        cam.sort()
        val p = FramePacer(30)
        val outs = ArrayList<FramePacer.Out>()
        var next = 0
        var now = cam.first()
        while (now < cam.last() + 50_000_000L) {
            while (next < cam.size && cam[next] + 40_000_000L <= now) { outs += p.onFrame(next.toLong(), cam[next], now); next++ }
            outs += p.tick(now); now += 4_000_000L
        }
        val pts = outs.map { it.ptsNs }
        val gaps = pts.zipWithNext { a, b -> b - a }
        assertTrue("no missing slot: largest spacing ${gaps.max()}", gaps.all { it < 1e9 / 30 * 1.03 })
        assertTrue("no doubled slot: smallest spacing ${gaps.min()}", gaps.all { it > 1e9 / 30 * 0.97 })
        val rate = (pts.size - 1) / ((pts.last() - pts.first()) / 1e9)
        assertTrue("rate $rate", abs(rate - 30) < 0.05)
        assertEquals(0L, p.superseded)
        assertEquals(cam.size.toLong(), p.shown)
        assertTrue("repeats ${p.repeats}", p.repeats in 90L..110L)   // 29.7 for 20 s: ~6; 25 for 20 s: 100
    }
}
