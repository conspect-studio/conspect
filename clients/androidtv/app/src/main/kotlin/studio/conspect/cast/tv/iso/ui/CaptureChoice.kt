package studio.conspect.cast.tv.iso.ui

/** One local review of a fixed camera and destination. Not permission or a network grant. */
internal class CaptureChoice(private val both: Boolean) {
    enum class Switch { SHARE_CAMERA, SHARE_MIC, SAVE_CAMERA, RECORD_MIC }
    data class Selection(val shareCamera: Boolean = false, val shareMic: Boolean = false,
        val saveCamera: Boolean = false, val recordMic: Boolean = false)

    private var current: Selection? = Selection()

    fun set(field: Switch, on: Boolean) {
        val old = current ?: return
        current = when (field) {
            Switch.SHARE_CAMERA -> old.copy(shareCamera = on)
            Switch.SHARE_MIC -> old.copy(shareMic = on)
            Switch.SAVE_CAMERA -> old.copy(saveCamera = both && on)
            Switch.RECORD_MIC -> old.copy(recordMic = both && on)
        }
    }

    fun ready() = current?.takeIf {
        if (both) it.shareCamera && it.saveCamera else it.shareCamera || it.shareMic
    }

    fun summary(): String {
        if (current == null) return "Review closed"
        val choice = ready() ?: return if (both) "Choose both camera switches to start." else "Choose a camera or microphone."
        val live = when {
            !choice.shareCamera -> "microphone only"
            choice.shareMic -> "video + mic"
            else -> "video only"
        }
        val file = when {
            !choice.saveCamera -> "No local recording."
            choice.recordMic -> "File: video + mic."
            else -> "File: silent."
        }
        return "Will share $live. $file"
    }

    fun submit(displayed: Selection): Selection? {
        if (ready() !== displayed) return null
        close()
        return displayed
    }

    fun close() { current = null }
}
