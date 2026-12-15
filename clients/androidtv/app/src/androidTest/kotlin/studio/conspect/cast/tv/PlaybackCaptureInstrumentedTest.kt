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

    private data class Started(val activity: Activity, val session: PlaybackSession, val player: ExoPlayer)

    /** Start the real activity and its HLS session against the feed; returns once frames render. */
    private fun startPlaying(load: ParsedLoad): Started {
        val target = instrumentation.targetContext
        val activity: Activity = instrumentation.startActivitySync(
            Intent(target, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
        assertTrue("MainActivity expected", activity is MainActivity)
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
        return Started(activity, session, p)
    }

    private fun awaitAck() {
        val ack = ackFile()
        waitFor("the host's capture acknowledgement", 120) { ack.exists() }
        ack.delete()
    }

    private fun advancing(p: ExoPlayer): Pair<Snapshot, Snapshot> {
        val first = onMain { snapshot(p) }
        Thread.sleep(3000)
        val second = onMain { snapshot(p) }
        assertTrue("position must advance: ${first.positionMs} -> ${second.positionMs}",
            second.positionMs - first.positionMs >= 2000)
        assertTrue("rendered frames must advance: ${first.rendered} -> ${second.rendered}",
            second.rendered > first.rendered)
        return first to second
    }

    @Test
    fun playsTheSyntheticFeedOpensTheTrackMenuAndSwitchesAudio() {
        val port = requireNotNull(args().getString("feedPort")).toInt()
        val token = requireNotNull(args().getString("feedToken"))
        val load = ParsedLoad("http://127.0.0.1:$port", token) // the debug network config allows this host only

        ackFile().delete() // a stale acknowledgement never counts
        var started = startPlaying(load)
        try {
            var p = started.player
            var activity = started.activity
            val (first, second) = advancing(p)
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

            // The host sends one D-pad DOWN (the focus ring moves to the second audio row) and CENTER.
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
            awaitAck()

            // Reopened after the Spanish switch: the menu must show the new selection and the audio must stay Spanish.
            waitFor("the reopened track menu to take window focus", 180) { !onMain { activity.hasWindowFocus() } }
            assertEquals("the switched audio is still selected", 1, onMain { snapshot(p).selectedAudio })
            status("menu-reopened")
            waitFor("the reopened dialog to close", 60) { onMain { activity.hasWindowFocus() } }
            assertEquals("closing the menu does not change audio", 1, onMain { snapshot(p).selectedAudio })
            status("menu-closed")

            // The host raises the font scale (a configuration change recreates the activity), then acknowledges.
            awaitAck()
            activity.finish()
            waitFor("the old activity to be destroyed", 30) { onMain { activity.isDestroyed } }
            started = startPlaying(load)
            p = started.player
            activity = started.activity
            val (e1, e2) = advancing(p)
            status(
                "playing-enlarged",
                "position_ms_1" to "${e1.positionMs}", "position_ms_2" to "${e2.positionMs}",
                "frames_1" to "${e1.rendered}", "frames_2" to "${e2.rendered}",
            )
            waitFor("the enlarged track menu to take window focus", 180) { !onMain { activity.hasWindowFocus() } }
            status("menu-open-enlarged")
            // The host walks DOWN to the last row and captures, then closes the dialog with BACK and acknowledges.
            awaitAck()
        } finally {
            started.activity.finish()
        }
    }
}
