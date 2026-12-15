package studio.conspect.cast.tv

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import androidx.media3.common.C
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.ExoPlayer
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import org.junit.runner.RunWith

/**
 * Evidence harness for the playback and track-menu screenshots (#848). Driven only by scripts/ci_capture.py, which is
 * why smoke's `-e class` never runs it and its expected test count stays 2.
 *
 * It drives the real [MainActivity] and the real [PlaybackSession] HLS path against a synthetic feed on the device's
 * own loopback (`adb reverse`), with no change to production code: it hands the session a [ParsedLoad] the way the
 * Cast LOAD callback would, which a debug build lets it do over cleartext 127.0.0.1 only. That replaces the Cast
 * sender, the engine and the https LOAD check, so this is NOT end-to-end Cast sender proof.
 *
 * Each `sendStatus` is a hand-off to the host script, which takes the screenshot and sends the real TV key (MENU, then
 * D-pad) through `adb shell input`. This test only observes the effect: window focus moves to the track dialog, and
 * the selected audio track changes. The feed token and URL are never put in a status.
 */
@UnstableApi
@RunWith(AndroidJUnit4::class)
class PlaybackCaptureInstrumentedTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()

    companion object {
        const val ACK_FILE = "capture-ack"
    }

    /** In the debug TARGET app's private files (studio.conspect.cast.tv): the host reaches it with `run-as` on that package. */
    private fun ackFile(): java.io.File {
        val dir = instrumentation.targetContext.filesDir
        dir.mkdirs()
        return java.io.File(dir, ACK_FILE)
    }

    private fun status(phase: String, vararg extra: Pair<String, String>) {
        val b = Bundle()
        b.putString("conspect_phase", phase)
        extra.forEach { (k, v) -> b.putString("conspect_$k", v) }
        instrumentation.sendStatus(1, b)
    }

    private fun args(): Bundle = InstrumentationRegistry.getArguments()

    private fun <T> onMain(block: () -> T): T {
        var out: Result<T>? = null
        instrumentation.runOnMainSync { out = runCatching(block) }
        return out!!.getOrThrow()
    }

    private fun waitFor(what: String, seconds: Int, check: () -> Boolean) {
        val end = System.currentTimeMillis() + seconds * 1000L
        while (System.currentTimeMillis() < end) {
            if (check()) return
            Thread.sleep(250)
        }
        fail("timed out after ${seconds}s waiting for $what")
    }

    private data class Snapshot(
        val state: Int, val positionMs: Long, val rendered: Int, val audio: Int, val text: Int, val selectedAudio: Int,
    )

    private fun snapshot(player: ExoPlayer): Snapshot {
        val counters = player.videoDecoderCounters
        counters?.ensureUpdated()
        val groups = player.currentTracks.groups
        val audio = groups.filter { it.type == C.TRACK_TYPE_AUDIO && it.isSupported } // the menu's own filter
        return Snapshot(
            player.playbackState, player.currentPosition, counters?.renderedOutputBufferCount ?: -1,
            audio.size, groups.count { it.type == C.TRACK_TYPE_TEXT }, audio.indexOfFirst { it.isSelected },
        )
    }

    @Test
    fun playsTheSyntheticFeedOpensTheTrackMenuAndSwitchesAudio() {
        val port = requireNotNull(args().getString("feedPort")).toInt()
        val token = requireNotNull(args().getString("feedToken"))
        val load = ParsedLoad("http://127.0.0.1:$port", token) // the debug network config allows this host only

        ackFile().delete() // a stale acknowledgement never counts
        val target = instrumentation.targetContext
        val activity: Activity = instrumentation.startActivitySync(
            Intent(target, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
        assertTrue("MainActivity expected", activity is MainActivity)
        try {
            val sessionField = MainActivity::class.java.getDeclaredField("session").apply { isAccessible = true }
            val session = sessionField.get(activity) as PlaybackSession
            onMain { session.start(load) }

            var player: ExoPlayer? = null
            waitFor("a player", 60) { player = onMain { session.player0 }; player != null }
            val p = player!!
            waitFor("playback to render frames", 90) {
                val s = onMain { snapshot(p) }
                s.state == Player.STATE_READY && s.positionMs > 1000 && s.rendered > 0
            }
            val first = onMain { snapshot(p) }
            Thread.sleep(3000)
            val second = onMain { snapshot(p) }
            assertTrue("position must advance: ${first.positionMs} -> ${second.positionMs}",
                second.positionMs - first.positionMs >= 2000)
            assertTrue("rendered frames must advance: ${first.rendered} -> ${second.rendered}",
                second.rendered > first.rendered)
            assertEquals("two audio renditions", 2, second.audio)
            assertEquals("two subtitle renditions", 2, second.text)
            assertEquals("the default audio rendition plays", 0, second.selectedAudio)
            status(
                "playing",
                "position_ms_1" to "${first.positionMs}", "position_ms_2" to "${second.positionMs}",
                "frames_1" to "${first.rendered}", "frames_2" to "${second.rendered}",
                "audio_tracks" to "${second.audio}", "text_tracks" to "${second.text}",
                "selected_audio" to "${second.selectedAudio}",
            )

            // The host now sends KEYCODE_MENU. Focus leaves the activity window only when the track dialog is shown.
            waitFor("the track menu to take window focus", 180) { !onMain { activity.hasWindowFocus() } }
            status("menu-open")

            // The host sends one D-pad DOWN (a ListView opens on its first row, so DOWN moves its selection to the
            // second audio row) and CENTER. The player must then really select the second audio track.
            waitFor("the second audio track to be selected", 180) { onMain { snapshot(p).selectedAudio } == 1 }
            waitFor("the dialog to close", 30) { onMain { activity.hasWindowFocus() } }
            val atSwitch = onMain { snapshot(p) }
            // Fresh samples taken after the switch itself, not reused from before it.
            waitFor("position and frames to advance after the switch", 60) {
                val s = onMain { snapshot(p) }
                s.state == Player.STATE_READY && s.selectedAudio == 1 &&
                    s.positionMs - atSwitch.positionMs >= 2000 && s.rendered > atSwitch.rendered
            }
            val after = onMain { snapshot(p) }
            status(
                "switched",
                "selected_audio" to "${after.selectedAudio}",
                "position_ms_at_switch" to "${atSwitch.positionMs}", "position_ms" to "${after.positionMs}",
                "frames_at_switch" to "${atSwitch.rendered}", "frames" to "${after.rendered}",
            )
            // The activity stays open until the host has taken its screenshot and touched the acknowledgement file
            // (`run-as` the debug target package), or 120 s pass. Nothing here is read from the app or the network.
            val ack = ackFile()
            waitFor("the host's capture acknowledgement", 120) { ack.exists() }
            ack.delete()
        } finally {
            // Deliberately not finishing the activity: finishing runs onDestroy -> PlaybackSession.dispose() -> NetWorker.dispose(),
            // whose thread.interrupt() hits `lock.wait()` in NetWorker.loop outside its try/catch and kills the process
            // with an uncaught InterruptedException (#848 run 49558044130 crash.log), which fails this instrumentation
            // after every assertion passed. That is a production defect (owner: the app); this harness must not alter
            // production code, so the activity is left to the instrumentation's own process teardown.
        }
    }
}
