package studio.conspect.cast.tv

import android.app.Activity
import android.content.Intent
import android.content.pm.ApplicationInfo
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
import java.net.URL
import java.security.KeyStore
import java.security.cert.CertificateFactory
import javax.net.ssl.HttpsURLConnection
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLHandshakeException
import javax.net.ssl.TrustManagerFactory

/**
 * Evidence harness for the playback and track-menu screenshots (#848). Driven only by scripts/ci_capture.py, which is
 * why smoke's `-e class` never runs it and its expected test count stays 2.
 *
 * Runs the real non-debug receiver against a synthetic HTTPS feed over adb reverse. The test uses the real LOAD URL
 * parser but does not invoke the Cast callback. Only this instrumented process trusts this run's fixture certificate.
 * This is not end-to-end Cast sender proof.
 *
 * Each `sendStatus` is a hand-off to the host script, which takes the screenshot and sends the real TV key (MENU, then
 * D-pad) through `adb shell input`. This test only observes the effect: window focus moves to the track dialog, and
 * the selected audio track changes. The feed token and URL are never put in a status.
 */
@UnstableApi
@RunWith(AndroidJUnit4::class)
class PlaybackCaptureInstrumentedTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()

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

    /** Live MainActivity instances. Must run on the main thread: callers wrap it in exactly one [onMain]. */
    private fun mainActivitiesOnMain(): List<Activity> {
        val reg = androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry.getInstance()
        return androidx.test.runner.lifecycle.Stage.values().flatMap { reg.getActivitiesInStage(it) }
            .filterIsInstance<MainActivity>().filter { !it.isDestroyed }
    }

    private fun finishAllMainActivities() {
        onMain { mainActivitiesOnMain().forEach { it.finish() } }
        waitFor("every MainActivity to be destroyed", 30) { onMain { mainActivitiesOnMain().isEmpty() } }
    }

    private fun fixtureResponse(url: String, timeoutMs: Int = 10_000): Int {
        val c = URL(url).openConnection() as HttpsURLConnection
        try {
            c.connectTimeout = timeoutMs
            c.readTimeout = timeoutMs
            c.instanceFollowRedirects = false
            return c.responseCode
        } finally {
            c.disconnect()
        }
    }

    private fun awaitAck(base: String, n: Int) {
        waitFor("the host's capture acknowledgement $n", 120) {
            try {
                fixtureResponse("${base}ack-$n", timeoutMs = 3_000) == 204
            } catch (_: java.net.SocketTimeoutException) {
                false
            }
        }
    }

    private fun withFixtureTrust(certificate: String, master: String, capture: () -> Unit) {
        val rejected = runCatching { fixtureResponse(master) }.exceptionOrNull()
        assertTrue(
            if (rejected == null) "fixture TLS unexpectedly trusted before the test"
            else "fixture TLS probe failed before certificate verification: ${rejected.javaClass.simpleName}",
            rejected is SSLHandshakeException,
        )
        val decoded = android.util.Base64.decode(certificate, android.util.Base64.DEFAULT)
        val cert = CertificateFactory.getInstance("X.509").generateCertificate(decoded.inputStream())
        val keys = KeyStore.getInstance(KeyStore.getDefaultType()).apply {
            load(null)
            setCertificateEntry("local-playback-fixture", cert)
        }
        val managers = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm()).apply { init(keys) }
        val tls = SSLContext.getInstance("TLS").apply { init(null, managers.trustManagers, null) }
        val previous = HttpsURLConnection.getDefaultSSLSocketFactory()
        try {
            HttpsURLConnection.setDefaultSSLSocketFactory(tls.socketFactory)
            assertEquals("fixture TLS health check failed", 200, fixtureResponse(master))
            capture()
        } finally {
            HttpsURLConnection.setDefaultSSLSocketFactory(previous)
        }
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

    /** The activity's effective font scale, as the app itself sees it (not just the system setting). */
    private fun fontScale(activity: Activity): String =
        onMain { activity.resources.configuration.fontScale }.toString()

    private data class RowFit(val top: Int, val bottom: Int, val viewTop: Int, val viewBottom: Int, val footerTop: Int,
                              val focused: Boolean, val desc: String)

    /**
     * Full view-tree bounds of the exact final Spanish subtitle row against its scroll viewport and footer, read from
     * the dialog's own window (the test process reads the app's views; nothing is added to the shipped app).
     */
    private val ROW_DESC = Regex("(Audio|Subtitles): .+, (selected|not selected)")

    @android.annotation.TargetApi(29) // the capture runs on API 36; minSdk 23 only applies to the shipped app
    private fun lastRowFit(): RowFit = onMain {
        val roots = android.view.inspector.WindowInspector.getGlobalWindowViews() // public API 29+
        fun all(v: android.view.View, out: MutableList<android.view.View>) {
            out += v
            if (v is android.view.ViewGroup) for (i in 0 until v.childCount) all(v.getChildAt(i), out)
        }
        var found: RowFit? = null
        for (root in roots) {
            val views = ArrayList<android.view.View>().also { all(root, it) }
            val tracks = views.filter { ROW_DESC.matches(it.contentDescription ?: "") }
            if (tracks.isEmpty()) continue
            val spanish = tracks.filter { (it.contentDescription ?: "").startsWith("Subtitles: Spanish") }
            assertEquals("exactly one Subtitles: Spanish row", 1, spanish.size)
            val row = spanish[0]
            assertTrue("the Spanish subtitle row is the last of ${tracks.size} rows", tracks.last() === row)
            var scroll: android.view.View? = row.parent as? android.view.View
            while (scroll != null && scroll !is android.widget.ScrollView) scroll = scroll.parent as? android.view.View
            val footer = root.findViewById<android.view.View>(idOf("track_menu_footer"))?.takeIf { it.isShown }
            val loc = IntArray(2)
            row.getLocationOnScreen(loc); val top = loc[1]
            scroll!!.getLocationOnScreen(loc); val viewTop = loc[1]
            footer?.getLocationOnScreen(loc)
            found = RowFit(top, top + row.height, viewTop, viewTop + (scroll.clipBounds?.bottom ?: scroll.height),
                if (footer == null) Int.MAX_VALUE else loc[1], row.isFocused, row.contentDescription.toString())
        }
        found ?: throw AssertionError("no Subtitles: Spanish row in any window")
    }

    private fun idOf(name: String): Int =
        instrumentation.targetContext.resources.getIdentifier(name, "id", instrumentation.targetContext.packageName)

    /**
     * Footer state of the open track dialog, found by view id (not by its displayed copy): whether it is really shown, its
     * text, and the rows measured from full screen bounds against the scroll viewport: partly or fully hidden below it
     * (the production rule counts a row as hidden when its bottom is below the viewport bottom).
     */
    @android.annotation.TargetApi(29)
    private fun footerState(): Array<Pair<String, String>> = onMain {
        val roots = android.view.inspector.WindowInspector.getGlobalWindowViews()
        var rows = 0; var partly = 0; var fully = 0
        var footer: android.view.View? = null
        for (root in roots) {
            val footerView = root.findViewById<android.view.View>(idOf("track_menu_footer")) ?: continue
            val scroll = root.findViewById<android.view.View>(idOf("track_menu_scroll"))
                ?: throw AssertionError("track menu scroll view id missing")
            footer = footerView
            val loc = IntArray(2)
            scroll.getLocationOnScreen(loc)
            val viewportTop = loc[1]; val viewportBottom = loc[1] + (scroll.clipBounds?.bottom ?: scroll.height)
            val views = ArrayList<android.view.View>()
            fun all(v: android.view.View) {
                views += v
                if (v is android.view.ViewGroup) for (i in 0 until v.childCount) all(v.getChildAt(i))
            }
            all(scroll)
            for (v in views.filter { ROW_DESC.matches(it.contentDescription ?: "") }) {
                v.getLocationOnScreen(loc)
                val top = loc[1]; val bottom = loc[1] + v.height
                rows++
                if (bottom > viewportBottom + 1) { if (top >= viewportBottom) fully++ else partly++ }
            }
        }
        val f = footer ?: throw AssertionError("no track menu footer view in any window")
        val shown = f.isShown
        arrayOf(
            "footer_visible" to "$shown",
            "footer_text" to ((f as? android.widget.TextView)?.text?.toString() ?: ""),
            "rows" to "$rows",
            "rows_hidden_partly" to "$partly", "rows_hidden_fully" to "$fully",
        )
    }

    @Test
    fun playsTheSyntheticFeedOpensTheTrackMenuAndSwitchesAudio() {
        val flags = instrumentation.targetContext.applicationInfo.flags
        assertEquals("playback capture requires the non-debug APK", 0, flags and ApplicationInfo.FLAG_DEBUGGABLE)
        assertTrue("release cleartext policy must remain off",
            !android.security.NetworkSecurityPolicy.getInstance().isCleartextTrafficPermitted("127.0.0.1"))
        val port = requireNotNull(args().getString("feedPort")).toInt()
        require(port in 1..65535)
        val token = requireNotNull(args().getString("feedToken"))
        val certificate = requireNotNull(args().getString("feedCertificate"))
        val base = "https://127.0.0.1:$port/cast/$token/"
        val load = checkNotNull(LoadUrl.parse(base + "master.m3u8")) { "fixture LOAD URL rejected" }
        withFixtureTrust(certificate, load.masterUrl) { capture(load, base) }
    }

    private fun capture(load: ParsedLoad, base: String) {
        try {
            var started = startPlaying(load)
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
                "font_scale" to fontScale(activity),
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
            // The activity stays open until the host has taken its screenshot and acknowledged through the feed.
            awaitAck(base, 1)

            // Reopened after the Spanish switch: the menu must show the new selection and the audio must stay Spanish.
            waitFor("the reopened track menu to take window focus", 180) { !onMain { activity.hasWindowFocus() } }
            assertEquals("the switched audio is still selected", 1, onMain { snapshot(p).selectedAudio })
            status("menu-reopened")
            waitFor("the reopened dialog to close", 60) { onMain { activity.hasWindowFocus() } }
            assertEquals("closing the menu does not change audio", 1, onMain { snapshot(p).selectedAudio })
            status("menu-closed")

            // The host raises the font scale (a configuration change recreates the activity), then acknowledges.
            awaitAck(base, 2)
            // The font change itself recreates the activity: finish every MainActivity instance (the stale reference and
            // its recreated successor), wait until none is left, then start a clean one at the new scale.
            finishAllMainActivities()
            started = startPlaying(load)
            p = started.player
            activity = started.activity
            val (e1, e2) = advancing(p)
            status(
                "playing-enlarged",
                "position_ms_1" to "${e1.positionMs}", "position_ms_2" to "${e2.positionMs}",
                "frames_1" to "${e1.rendered}", "frames_2" to "${e2.rendered}",
                "font_scale" to fontScale(activity),
                "audio_tracks" to "${e2.audio}", "text_tracks" to "${e2.text}", "selected_audio" to "${e2.selectedAudio}",
            )
            waitFor("the enlarged track menu to take window focus", 180) { !onMain { activity.hasWindowFocus() } }
            status("menu-open-enlarged", *footerState()) // before any scroll: the footer must count the hidden rows
            // The host walks DOWN to the end and acknowledges; the exact final Spanish subtitle row is then measured
            // against its scroll viewport and footer with real view bounds, and reported for the host's screenshot.
            awaitAck(base, 3)
            val fit = lastRowFit()
            status(
                "last-row",
                "row" to fit.desc, "row_focused" to "${fit.focused}",
                "row_top" to "${fit.top}", "row_bottom" to "${fit.bottom}",
                "viewport_top" to "${fit.viewTop}", "viewport_bottom" to "${fit.viewBottom}",
                "footer_top" to "${fit.footerTop}",
                *footerState(), // after the scroll to the end: the footer must be gone
            )
            // The host captures, closes the dialog with BACK and acknowledges.
            awaitAck(base, 4)
        } finally {
            runCatching { finishAllMainActivities() }
        }
    }
}
