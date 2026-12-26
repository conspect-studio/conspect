package studio.conspect.cast.tv.live.ui

import studio.conspect.cast.tv.live.service.Check
import studio.conspect.cast.tv.live.service.CheckRow
import studio.conspect.cast.tv.live.service.CheckState

/** The readiness list opened from the chip (board r4-27): plain words, what it could interrupt, one fix each. */
internal enum class Fix { GRANT_CAMERA, GRANT_MIC, GRANT_NOTIFICATIONS, NOTIFICATION_SETTINGS, ALLOW_BACKGROUND, DATA_SAVER, OPEN_GUIDE, MARK_DONE, NONE }

internal data class ReadinessItem(val check: Check, val title: String, val state: String?, val why: String?,
    val fixes: List<Pair<Fix, String>>, val ok: Boolean,
    /** What is wrong and what to do, for the chip when it is the only item (lead: "Allow running in background:
     *  Battery optimised" read as a contradiction). Null: "title: state" already says it. */
    val headline: String? = null)

internal object ReadinessList {
    const val SHOWN_ONCE = "Conspect keeps broadcasting when you leave the app or lock the phone. Only Stop ends it."

    fun items(rows: List<CheckRow>): Pair<List<ReadinessItem>, List<ReadinessItem>> {
        val all = rows.map(::item)
        return all.filter { !it.ok } to all.filter { it.ok }
    }

    private fun item(r: CheckRow): ReadinessItem {
        val ok = r.state == CheckState.OK
        return when (r.check) {
            Check.CAMERA -> ReadinessItem(r.check, "Camera", if (ok) "Allowed" else "Not allowed",
                if (ok) null else "The picture cannot be sent.", if (ok) emptyList() else listOf(Fix.GRANT_CAMERA to "Allow"), ok)
            Check.MICROPHONE -> ReadinessItem(r.check, "Microphone", if (ok) "Allowed" else "Not allowed",
                if (ok) null else "Sound cannot be sent.", if (ok) emptyList() else listOf(Fix.GRANT_MIC to "Allow"), ok)
            Check.NOTIFICATIONS -> if (!ok && r.detail == studio.conspect.cast.tv.live.service.Readiness.SETTINGS_OFF)
                ReadinessItem(r.check, "Notifications", "Off in Settings",
                    "You would not see that sending stopped or that the battery is low, and Stop is not in the shade.",
                    listOf(Fix.NOTIFICATION_SETTINGS to "Open settings"), ok)
            else ReadinessItem(r.check, "Notifications", if (ok) "Allowed" else "Off",
                if (ok) null else "You would not see that sending stopped, and Stop is not in the shade.",
                if (ok) emptyList() else listOf(Fix.GRANT_NOTIFICATIONS to "Allow"), ok)
            Check.BATTERY_EXEMPTION -> ReadinessItem(r.check, "Battery optimisation", if (ok) "Off for Conspect" else "On",
                if (ok) null else "Android may stop your broadcast when the screen is off.",
                if (ok) emptyList() else listOf(Fix.ALLOW_BACKGROUND to "Turn off battery optimisation"), ok,
                headline = if (ok) null else "Android may stop your broadcast. Turn off battery optimisation")
            Check.BACKGROUND_DATA -> ReadinessItem(r.check, "Background data", if (ok) "On" else "Data saver on",
                if (ok) null else "Sending may stop on mobile data when you leave the app.",
                if (ok) emptyList() else listOf(Fix.DATA_SAVER to "Fix"), ok)
            Check.MAKER_BATTERY -> ReadinessItem(r.check, "Phone maker battery settings", if (ok) "Marked as done" else "Not checked",
                if (ok) null else "Some phones close apps on their own. A short guide shows the setting for this phone.",
                if (ok) emptyList() else listOf(Fix.OPEN_GUIDE to "Open guide", Fix.MARK_DONE to "Mark as done"), ok)
            Check.BATTERY -> ReadinessItem(r.check, "Battery", r.detail, if (ok) null else "Below 20 % is the only battery warning.",
                emptyList(), ok)
            Check.STORAGE -> ReadinessItem(r.check, "Storage for the ISO", if (ok) "Enough" else "Low",
                if (ok) null else "The recording stops when storage is full; live continues.", emptyList(), ok)
        }
    }
}
