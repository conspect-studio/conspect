package studio.conspect.cast.tv.live.service

/**
 * Readiness before Go live (owner decision, #1070): what is missing and what it could interrupt, in plain words. The
 * user may go on anyway. Pure; [ReadinessProbe] reads the platform.
 */
internal enum class Check { CAMERA, MICROPHONE, NOTIFICATIONS, BATTERY_EXEMPTION, BACKGROUND_DATA, MAKER_BATTERY, BATTERY, STORAGE }

internal enum class CheckState { OK, MISSING, ADVICE }

internal data class CheckRow(val check: Check, val state: CheckState, val detail: String? = null)

internal data class Facts(
    val wantCamera: Boolean,
    val wantMic: Boolean,
    val wantIso: Boolean,
    val camera: Boolean,
    val mic: Boolean,
    /** Null below Android 13, where notifications need no runtime grant. */
    val notifications: Boolean?,
    val batteryExempt: Boolean,
    /** ConnectivityManager.restrictBackgroundStatus == ENABLED (Data Saver blocks this app in the background). */
    val dataSaverBlocks: Boolean,
    /** Background data turned off for this app (NetworkPolicy); null when unknown. */
    val backgroundDataOff: Boolean?,
    /** Known aggressive OEM battery manager (dontkillmyapp.com list), lower-case manufacturer. */
    val manufacturer: String,
    val batteryPercent: Int,
    val charging: Boolean,
    val freeBytes: Long,
    /** The user marked the maker's battery steps as done (persisted; Android cannot read the OEM setting). */
    val makerDone: Boolean = false,
    /**
     * Lead (#1070): alerts can really show: the app's notifications are on (areNotificationsEnabled, every API) and
     * our alert channels are not turned off. Null when unknown. Every "interrupted", "not sending" and battery alert
     * depends on it; a warning, never a block on going live.
     */
    val notificationsShown: Boolean? = null,
)

/**
 * Lead (#1070): what an "Allow" tap does. Android answers "no rationale" both before the first request and after a
 * permanent denial, so whether we asked before is remembered: never asked, or denied once (rationale), the prompt;
 * denied for good, the app's settings (the prompt would not show and the button would be dead).
 */
internal enum class Ask { PROMPT, SETTINGS }

internal object PermissionAsk {
    /** A new Go live tap after camera denial can start with the selected mic instead. */
    fun cameraForStart(wantCamera: Boolean, granted: Boolean, askedBefore: Boolean, wantMic: Boolean): Boolean =
        wantCamera && (granted || !askedBefore || !wantMic)

    fun of(granted: Boolean, askedBefore: Boolean, rationale: Boolean): Ask? = when {
        granted -> null
        !askedBefore || rationale -> Ask.PROMPT
        else -> Ask.SETTINGS
    }
}

internal object Readiness {
    private val AGGRESSIVE = setOf("xiaomi", "redmi", "poco", "huawei", "honor", "oppo", "realme", "oneplus", "vivo",
        "iqoo", "samsung", "meizu", "asus", "wiko", "lenovo", "tecno", "infinix", "itel")
    /** About 20 minutes of a 1080p ISO at the default rate plus headroom. */
    const val LOW_STORAGE_BYTES = 2L * 1024 * 1024 * 1024
    /** A warning only under a real threshold, never merely because the phone is not charging. */
    const val LOW_BATTERY = 20
    /** [CheckRow.detail] of a notifications row whose grant is fine but whose alerts are off in settings. */
    const val SETTINGS_OFF = "settings"

    fun rows(f: Facts): List<CheckRow> = buildList {
        if (f.wantCamera) add(CheckRow(Check.CAMERA, if (f.camera) CheckState.OK else CheckState.MISSING))
        if (f.wantMic) add(CheckRow(Check.MICROPHONE, if (f.mic) CheckState.OK else CheckState.MISSING))
        when {
            f.notifications == false -> add(CheckRow(Check.NOTIFICATIONS, CheckState.MISSING))
            // Granted (or no grant below 13) but turned off in settings: the alerts never show either.
            f.notificationsShown == false -> add(CheckRow(Check.NOTIFICATIONS, CheckState.MISSING, SETTINGS_OFF))
            f.notifications != null || f.notificationsShown != null -> add(CheckRow(Check.NOTIFICATIONS, CheckState.OK))
        }
        add(CheckRow(Check.BATTERY_EXEMPTION, if (f.batteryExempt) CheckState.OK else CheckState.MISSING))
        add(CheckRow(Check.BACKGROUND_DATA,
            if (f.dataSaverBlocks || f.backgroundDataOff == true) CheckState.MISSING else CheckState.OK))
        if (f.manufacturer.lowercase() in AGGRESSIVE)
            add(CheckRow(Check.MAKER_BATTERY, if (f.makerDone) CheckState.OK else CheckState.ADVICE, f.manufacturer))
        add(CheckRow(Check.BATTERY, if (f.charging || f.batteryPercent >= LOW_BATTERY) CheckState.OK else CheckState.ADVICE,
            "${f.batteryPercent} %"))
        if (f.wantIso) add(CheckRow(Check.STORAGE, if (f.freeBytes >= LOW_STORAGE_BYTES) CheckState.OK else CheckState.ADVICE))
    }

    /** All required items present: "Ready". Otherwise the primary action is "Go on anyway". */
    fun ready(rows: List<CheckRow>) = rows.none { it.state == CheckState.MISSING }

    /** Before the first Go live the full list; afterwards only rows that changed to not-OK. */
    fun short(rows: List<CheckRow>, lastOk: Set<Check>) = rows.filter { it.state != CheckState.OK && it.check in lastOk }

    /** Camera or mic missing for what the user wants: Go live cannot send that track (the rest may still go). */
    fun blocksTrack(rows: List<CheckRow>, c: Check) = rows.any { it.check == c && it.state == CheckState.MISSING }
}
