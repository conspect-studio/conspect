package studio.conspect.cast.tv.iso.library

import android.app.Activity
import android.app.Dialog
import android.content.Intent
import android.graphics.Color
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.text.format.DateFormat
import android.text.format.Formatter
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.window.OnBackInvokedDispatcher
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.LinearLayout.LayoutParams
import android.widget.Toast
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.FileDataSource
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.ProgressiveMediaSource
import androidx.media3.ui.PlayerView
import studio.conspect.cast.tv.R
import studio.conspect.cast.tv.R.string as S
import studio.conspect.cast.tv.iso.IsoController
import java.util.Date

@UnstableApi
class IsoLibraryActivity : Activity() {
    private val ui by lazy { LibraryViews(this) }
    private val controller by lazy { IsoController.get(this) }
    private var page: LibraryPage? = null
    private var selected: String? = null
    private var pendingExport: String? = null
    private var modal: Dialog? = null
    private var player: ExoPlayer? = null
    private var working = false
    private val expanded get() = resources.configuration.run { screenWidthDp >= 840 && fontScale < 1.5f }
    private val alive get() = !isDestroyed && !isFinishing

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        if (Build.VERSION.SDK_INT >= 33) {
            onBackInvokedDispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, ::back)
        }
        pendingExport = state?.getString("picker")
        // A recreated picker delivers its result before resume. Do not race it with a disk read.
        if (pendingExport == null) load(state?.getString("anchor"), state?.getString("selected"))
        else progress(S.iso_library_loading)
    }

    override fun onSaveInstanceState(out: Bundle) {
        out.putString("picker", pendingExport)
        out.putString("selected", selected)
        out.putString("anchor", selected ?: currentFocus?.tag as? String ?: page?.let { it.rows.getOrNull(it.start)?.id })
        super.onSaveInstanceState(out)
    }

    private fun load(anchor: String? = null, detail: String? = null, focusExport: Boolean = false) {
        progress(S.iso_library_loading)
        controller.library({ it.page(anchor) }) { result ->
            if (!alive) return@library
            working = false
            page = result.getOrNull()
            if (page == null) {
                progress(S.iso_library_error, retry = true)
            } else {
                val row = page!!.rows.find { it.id == detail }
                if (row != null) showDetail(row, focusExport) else showList(anchor)
            }
        }
    }

    private fun display(content: View, focus: View?) = with(ui) {
        val root = FrameLayout(this@IsoLibraryActivity).apply {
            setBackgroundColor(ink)
            setOnApplyWindowInsetsListener { view, insets ->
                @Suppress("DEPRECATION")
                view.setPadding(insets.systemWindowInsetLeft, insets.systemWindowInsetTop,
                    insets.systemWindowInsetRight, insets.systemWindowInsetBottom)
                insets
            }
            val width = if (!expanded && resources.configuration.screenWidthDp >= 680) dp(620) else MATCH_PARENT
            addView(content, FrameLayout.LayoutParams(width, MATCH_PARENT, Gravity.CENTER_HORIZONTAL))
        }
        setContentView(root)
        root.requestApplyInsets()
        focus?.restoreFocus()
        focus?.post {
            if (focus.hasFocus()) focus.requestRectangleOnScreen(android.graphics.Rect(0, 0, focus.width, focus.height), true)
        }
    }

    private fun progress(message: Int, retry: Boolean = false) = with(ui) {
        working = !retry
        releasePlayer()
        val action = if (retry) button(S.iso_library_retry, blue) { load() } else null
        display(scroll(column(20).apply {
            item(text(getString(message), 18, white, true))
            if (action != null) {
                item(action)
                item(button(S.iso_library_camera) { finish() })
            }
        }), action)
    }

    private fun name(row: LibraryRow) = getString(S.iso_library_take, row.shortId)
    private fun pair(a: String, b: String) = getString(S.iso_library_metadata, a, b)
    private fun size(row: LibraryRow) = Formatter.formatShortFileSize(this, requireNotNull(row.clip).bytes)

    private fun header(back: View) = with(ui) {
        column().apply {
            val compact = resources.configuration.run { fontScale > 1.3f || screenWidthDp < 360 }
            if (!compact) {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                addView(ImageView(context).apply { setImageResource(R.drawable.conspect_mark) }, dp(32), dp(32))
                addView(text(getString(S.iso_library_brand), 18, white, true).apply { pad(8) }, LayoutParams(0, WRAP_CONTENT, 1f))
            }
            addView(back, if (compact) MATCH_PARENT else WRAP_CONTENT, WRAP_CONTENT)
        }
    }

    private fun showList(anchor: String? = null): Unit = with(ui) {
        releasePlayer()
        selected = null
        val data = requireNotNull(page)
        val camera = button(S.iso_library_camera) { finish() }
        val content = column(18)
        val setup = button(if (data.rows.isEmpty()) S.iso_library_first else S.iso_library_setup, blue) { finish() }
        var target: View? = null
        with(content) {
            if (!expanded) item(header(camera), 0)
            item(text(getString(S.iso_library_title), 28, white, true))
            item(text(getString(S.iso_library_private)))
            if (data.rows.isEmpty()) item(text(getString(S.iso_library_empty), 20, white, true), 32)
            if (data.start > 0) item(button(S.iso_library_previous) { load(data.rows[data.start - PAGE_SIZE].id) })
            var group = ""
            for (row in data.rows.drop(data.start).take(PAGE_SIZE)) {
                val date = row.clip?.let { DateFormat.getMediumDateFormat(context).format(Date(it.modifiedAtMillis)) }
                    ?: getString(S.iso_library_incomplete)
                if (date != group) {
                    group = date
                    item(text(group, 18, blue, true), 24)
                }
                val entry = recording(row, data.previews[row.id])
                if (target == null || anchor == row.id) target = entry
                item(entry)
            }
            data.rows.getOrNull(data.start + PAGE_SIZE)?.let { next ->
                item(button(S.iso_library_next) { load(next.id) })
            }
        }
        val pane = column().apply {
            addView(scroll(content), LayoutParams(MATCH_PARENT, 0, 1f))
            addView(setup, LayoutParams(if (expanded) dp(360) else MATCH_PARENT, WRAP_CONTENT).apply {
                gravity = Gravity.START
                setMargins(dp(18), dp(8), dp(18), dp(16))
            })
        }
        display(if (expanded) rail(camera, pane) else pane, target ?: camera)
    }

    private fun rail(camera: View, pane: View) = with(ui) {
        LinearLayout(this@IsoLibraryActivity).apply {
            addView(scroll(column(14).apply {
                setBackgroundColor(0xff10131a.toInt())
                item(text(getString(S.iso_library_brand), 20, white, true))
                item(camera, 36)
                item(button(S.iso_library_title, blue) { showList(selected) })
            }).apply { isFillViewport = true }, dp(206), MATCH_PARENT)
            addView(pane, LayoutParams(0, MATCH_PARENT, 1f))
        }
    }

    private fun recording(row: LibraryRow, preview: Preview?) = with(ui) {
        column(12).apply {
            tag = row.id
            control(card, 16) { showDetail(row) }
            gravity = Gravity.CENTER_VERTICAL
            if (preview?.frame != null && resources.configuration.fontScale <= 1.3f && resources.configuration.screenWidthDp >= 360) {
                orientation = LinearLayout.HORIZONTAL
                addView(ImageView(context).apply {
                    scaleType = ImageView.ScaleType.CENTER_CROP
                    setImageBitmap(preview.frame)
                }, LayoutParams(dp(92), dp(58)).apply { marginEnd = dp(14) })
            }
            val title = name(row)
            val status = getString(if (row.clip == null) S.iso_library_incomplete else S.iso_library_saved)
            val info = row.clip?.let { clip ->
                pair(preview?.length ?: DateFormat.getTimeFormat(context).format(Date(clip.modifiedAtMillis)), size(row))
            }
            contentDescription = listOfNotNull(title, status, info).joinToString(", ")
            addView(column().apply {
                item(text(title, 17, white, true), 0)
                item(text(status, 15, if (info == null) amber else green, true), 2)
                if (info != null) item(text(info, 15), 3)
            }, MATCH_PARENT, WRAP_CONTENT)
        }
    }

    private fun showDetail(row: LibraryRow, focusExport: Boolean = false): Unit = with(ui) {
        selected = row.id
        val preview = page?.previews?.get(row.id)
        val camera = button(S.iso_library_camera) { finish() }
        val back = button(S.iso_library_title) { showList(row.id) }
        val play = button(S.iso_library_play, blue) {}
        val export = button(S.iso_library_export) { chooseDestination(row) }
        val delete = button(S.iso_library_delete) {}
        delete.setOnClickListener {
            player?.pause()
            modal = confirm(name(row), delete) { delete(row) }
        }
        val content = column(18).apply {
            if (!expanded) item(header(back), 0)
            item(text(name(row), 26, white, true))
            if (preview == null) {
                item(text(getString(S.iso_library_incomplete), 20, amber, true))
                item(text(getString(S.iso_library_reason)))
            } else {
                val surface = PlayerView(context).apply {
                    useController = false
                    isFocusable = false
                    setBackgroundColor(Color.BLACK)
                }
                val poster = ImageView(context).apply { setImageBitmap(preview.frame) }
                item(object : FrameLayout(context) {
                    override fun onMeasure(width: Int, height: Int) {
                        super.onMeasure(width, MeasureSpec.makeMeasureSpec(MeasureSpec.getSize(width) * 9 / 16, MeasureSpec.EXACTLY))
                    }
                }.apply {
                    addView(surface)
                    addView(poster)
                })
                val label = getString(S.iso_library_play)
                play.text = preview.length?.let { pair(label, it) } ?: label
                play.setOnClickListener {
                    if (player == null) {
                        val video = ExoPlayer.Builder(context).build()
                        player = video
                        surface.player = video
                        video.addListener(object : Player.Listener {
                            override fun onRenderedFirstFrame() { poster.visibility = View.GONE }
                            override fun onIsPlayingChanged(isPlaying: Boolean) {
                                play.setText(if (isPlaying) S.iso_library_pause else S.iso_library_play)
                            }
                            override fun onPlayerError(error: PlaybackException) {
                                if (player !== video) return
                                surface.player = null
                                releasePlayer()
                                poster.visibility = View.VISIBLE
                                play.setText(S.iso_library_play)
                                notice(S.iso_library_player_error)
                            }
                        })
                        // Restrict the media source to a store-validated local file. No network fallback.
                        video.setMediaSource(ProgressiveMediaSource.Factory(FileDataSource.Factory())
                            .createMediaSource(MediaItem.fromUri(Uri.fromFile(preview.file))))
                        video.prepare()
                    }
                    togglePlayback()
                }
                item(play)
                if (preview.width != null && preview.height != null) {
                    item(text(getString(S.iso_library_dimensions, preview.width, preview.height, size(row))))
                } else item(text(size(row)))
                preview.audio?.let { item(text(getString(if (it) S.iso_library_audio else S.iso_library_silent)), 2) }
                item(column(16).apply {
                    background = shape(card)
                    item(text(getString(S.iso_library_clock), 16, amber, true), 0)
                    item(text(getString(S.iso_library_copy), 15), 8)
                }, 20)
                item(export, 20)
            }
            item(delete)
        }
        val pane = scroll(content)
        display(if (expanded) rail(camera, pane) else pane, when {
            preview == null -> delete
            focusExport -> export
            else -> play
        })
    }

    private fun togglePlayback() {
        player?.run {
            if (playbackState == Player.STATE_ENDED) {
                seekTo(0)
                play()
            } else if (playWhenReady) pause() else play()
        }
    }

    private fun releasePlayer() {
        player?.release()
        player = null
    }

    private fun chooseDestination(row: LibraryRow) {
        player?.pause()
        pendingExport = row.id
        try {
            startActivityForResult(exportIntent(row), EXPORT)
        } catch (_: RuntimeException) {
            pendingExport = null
            notice(S.iso_library_export_error)
        }
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != EXPORT) return
        val id = pendingExport ?: return
        pendingExport = null
        val uri = data?.data
        if (resultCode != RESULT_OK || uri?.scheme != "content" || uri.authority.isNullOrBlank()) {
            if (resultCode == RESULT_OK) notice(S.iso_library_export_error)
            load(id, id, true)
            return
        }
        progress(S.iso_library_copying)
        val resolver = applicationContext.contentResolver
        controller.library({ store ->
            val length = store.playbackFile(id).length()
            check(length > 0)
            checkNotNull(resolver.openOutputStream(uri, "wt")).use { check(store.export(id, it) == length) }
        }) { result ->
            if (alive) {
                notice(if (result.isSuccess) S.iso_library_exported else S.iso_library_export_error)
                load(id, id, true)
            }
        }
    }

    private fun delete(row: LibraryRow) {
        val next = page?.rows?.focusAfterDelete(row.id)
        progress(S.iso_library_deleting)
        controller.library({ check(it.delete(row.id)) }) { result ->
            if (alive) {
                notice(if (result.isSuccess) S.iso_library_deleted else S.iso_library_delete_error)
                if (result.isSuccess) load(next) else load(row.id, row.id)
            }
        }
    }

    private fun notice(message: Int) = Toast.makeText(this, message, Toast.LENGTH_LONG).show()

    override fun onPause() {
        player?.pause()
        super.onPause()
    }

    override fun onDestroy() {
        modal?.dismiss()
        releasePlayer()
        super.onDestroy()
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        if (keyCode == KeyEvent.KEYCODE_ESCAPE) {
            back()
            return true
        }
        return super.onKeyUp(keyCode, event)
    }

    @Deprecated("Native Activity navigation")
    override fun onBackPressed() = back()

    private fun back() {
        if (!working && selected != null && page != null) showList(selected) else finish()
    }

    private companion object { const val EXPORT = 860 }
}

internal fun exportIntent(row: LibraryRow): Intent {
    requireNotNull(row.clip)
    return Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
        addCategory(Intent.CATEGORY_OPENABLE)
        type = "video/mp4"
        putExtra(Intent.EXTRA_TITLE, "Conspect-${row.shortId}.mp4")
    }
}
