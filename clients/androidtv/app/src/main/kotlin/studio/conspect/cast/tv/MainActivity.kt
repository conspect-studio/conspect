package studio.conspect.cast.tv

import android.app.Activity
import android.app.AlertDialog
import android.view.KeyEvent
import androidx.media3.common.C
import androidx.media3.common.TrackSelectionOverride
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.os.Build
import android.os.Bundle
import android.view.Gravity
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import android.support.v4.media.session.MediaSessionCompat
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.session.MediaSession
import androidx.media3.ui.PlayerView
import com.google.android.gms.cast.MediaLoadRequestData
import com.google.android.gms.cast.tv.CastReceiverContext
import com.google.android.gms.cast.tv.media.MediaLoadCommandCallback
import com.google.android.gms.tasks.Task
import com.google.android.gms.tasks.Tasks

/** Idle screen when opened by hand; the Cast Connect receiver and player surface when launched by a cast. */
@UnstableApi
class MainActivity : Activity(), PlayerHost {
    private lateinit var playerView: PlayerView
    private lateinit var idle: android.view.View
    private var session: PlaybackSession? = null
    private var mediaSession: MediaSession? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val root = FrameLayout(this).apply { setBackgroundColor(Color.rgb(8, 13, 23)) }
        playerView = PlayerView(this).apply { useController = false; visibility = android.view.View.GONE }
        val idleContent = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(104), dp(48), dp(80), dp(48))
        }
        val identity = idleLabel("CONSPECT", 24f, Color.rgb(105, 224, 195), Typeface.BOLD).apply {
            letterSpacing = 0.14f
        }
        val headline = idleLabel("Cast to this TV.", 56f, Color.WHITE, Typeface.BOLD).apply {
            setPadding(0, dp(72), 0, dp(36))
        }
        val instruction = idleLabel(
            "Open Conspect in Chrome or Edge on a computer or Android phone.",
            27f,
            Color.rgb(194, 206, 222),
            Typeface.NORMAL,
        ).apply {
            setLineSpacing(dp(10).toFloat(), 1f)
        }
        val action = idleLabel("Select Cast, then choose this TV.", 27f, Color.rgb(194, 206, 222), Typeface.NORMAL).apply {
            setPadding(0, dp(24), 0, 0)
        }
        val version = idleLabel("VERSION ${BuildConfig.VERSION_NAME}", 19f, Color.rgb(154, 171, 193), Typeface.NORMAL).apply {
            letterSpacing = 0.08f
            setPadding(0, dp(76), 0, 0)
        }
        idleContent.addView(identity)
        idleContent.addView(headline)
        idleContent.addView(instruction)
        idleContent.addView(action)
        idleContent.addView(version)
        val rail = android.view.View(this).apply { setBackgroundColor(Color.rgb(105, 224, 195)) }
        val row = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        row.addView(rail, LinearLayout.LayoutParams(dp(4), ViewGroup.LayoutParams.MATCH_PARENT))
        row.addView(idleContent, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, 1f))
        val idleFrame = FrameLayout(this).apply {
            addView(row, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        }
        idle = idleFrame
        val mp = ViewGroup.LayoutParams.MATCH_PARENT
        root.addView(playerView, FrameLayout.LayoutParams(mp, mp))
        root.addView(idleFrame, FrameLayout.LayoutParams(mp, mp))
        setContentView(root)

        val ctx = CastReceiverContext.getInstance()
        val memory = FailureMemory(PrefsFailureStore(applicationContext), Clock { System.currentTimeMillis() })
        session = PlaybackSession(
            context = applicationContext,
            host = this,
            receiver = ReceiverInfo(BuildConfig.VERSION_NAME, Build.VERSION.SDK_INT),
            memory = memory,
            onState = { /* media status comes from the MediaSession */ },
            onReportJson = { json -> runCatching { ctx.sendMessage(CAST_NAMESPACE, null, json) } },
            onEnded = { runOnUiThread { showIdle() } },
        )
        ctx.mediaManager.setMediaLoadCommandCallback(object : MediaLoadCommandCallback() {
            override fun onLoad(senderId: String?, request: MediaLoadRequestData): Task<MediaLoadRequestData> {
                val parsed = LoadUrl.parse(LoadCheck.urlOf(request))
                    ?: return Tasks.forException(LoadCheck.reject())
                runOnUiThread { session?.start(parsed) }
                return Tasks.forResult(request)
            }
        })
        handle(intent)
    }

    /**
     * Remote: MENU, or a long press of the centre button, opens the track menu (audio, then text when the
     * stream has any). The dialog is a plain list the D-pad drives; choosing a row switches the track in place.
     */
    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        val open = keyCode == KeyEvent.KEYCODE_MENU ||
            (keyCode == KeyEvent.KEYCODE_DPAD_CENTER && event.isLongPress)
        if (open && showTrackMenu()) return true
        return super.onKeyDown(keyCode, event)
    }

    private fun showTrackMenu(): Boolean {
        val player = session?.player0 ?: return false
        val groups = player.currentTracks.groups
        val audio = groups.filter { it.type == C.TRACK_TYPE_AUDIO && it.isSupported }
        val text = groups.filter { it.type == C.TRACK_TYPE_TEXT }
        if (audio.size < 2 && text.isEmpty()) return false
        val labels = ArrayList<String>()
        val actions = ArrayList<() -> Unit>()
        val audioNames = TrackMenu.audioLabels(
            audio.map { it.mediaTrackGroup.getFormat(0).language },
            session?.audioSlots ?: emptyList(),
        )
        audio.forEachIndexed { i, g ->
            labels += (if (g.isSelected) "● " else "○ ") + "Audio: " + audioNames[i]
            actions += {
                player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
                    .setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, 0)).build()
            }
        }
        if (text.isNotEmpty()) {
            val anyOn = text.any { it.isSelected }
            labels += (if (!anyOn) "● " else "○ ") + "Subtitles: off"
            actions += {
                player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
                    .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true).build()
            }
            text.forEachIndexed { i, g ->
                val lang = g.mediaTrackGroup.getFormat(0).language
                labels += (if (g.isSelected) "● " else "○ ") + "Subtitles: " + (lang ?: "Track ${i + 1}")
                actions += {
                    player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
                        .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false)
                        .setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, 0)).build()
                }
            }
        }
        AlertDialog.Builder(this)
            .setTitle("Tracks")
            .setItems(labels.toTypedArray()) { d, which -> actions[which](); d.dismiss() }
            .show()
        return true
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handle(intent)
    }

    private fun handle(intent: Intent?) {
        if (intent != null) CastReceiverContext.getInstance().mediaManager.onNewIntent(intent)
    }

    override fun onStart() {
        super.onStart()
        CastReceiverContext.getInstance().start()
    }

    override fun onDestroy() {
        session?.dispose() // one network worker per Activity instance: shut down with it
        session = null
        super.onDestroy()
    }

    override fun onStop() {
        session?.stop()
        showIdle()
        CastReceiverContext.getInstance().stop()
        super.onStop()
    }

    private fun showIdle() {
        playerView.visibility = android.view.View.GONE
        idle.visibility = android.view.View.VISIBLE
    }

    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).toInt()

    private fun idleLabel(text: String, size: Float, color: Int, style: Int) = TextView(this).apply {
        this.text = text
        setTextColor(color)
        textSize = size
        typeface = Typeface.create("sans-serif", style)
        gravity = Gravity.START or Gravity.CENTER_VERTICAL
        includeFontPadding = false
    }

    override fun attach(player: ExoPlayer) {
        runOnUiThread {
            playerView.player = player
            playerView.visibility = android.view.View.VISIBLE
            idle.visibility = android.view.View.GONE
            mediaSession?.release()
            // Media status comes from this session; no title or URL (the URL holds the token).
            val ms = MediaSession.Builder(this, player).build()
            mediaSession = ms
            CastReceiverContext.getInstance().mediaManager.setSessionCompatToken(
                MediaSessionCompat.Token.fromToken(ms.platformToken),
            )
        }
    }

    override fun detach() {
        runOnUiThread {
            CastReceiverContext.getInstance().mediaManager.setSessionCompatToken(null)
            mediaSession?.release()
            mediaSession = null
            playerView.player = null
        }
    }
}
