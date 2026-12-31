package studio.conspect.cast.tv.live.service

/**
 * The live service's rules (owner decision, #1070, as corrected by the lead), pure so they are testable:
 * - Capture STARTS only on the user's tap ([LiveEvent.UserStart], [LiveEvent.ResumeTap]).
 * - Only the user's explicit stop ends it: the hold-to-stop in the app, the notification's Stop + confirm, or
 *   Android's own Stop (task manager) / force-stop (seen at the next start as a user-requested exit). Swiping the
 *   notification away is NOT a stop: it is re-posted at once. Lock, Home, recents swipe, rotation and activity death
 *   change nothing. A flat battery ends it safely ("Ended: battery").
 * - The notification's Stop stops live only and says so; the ISO has its own stop. The service ends when neither runs.
 * - A killed process cannot reopen camera or mic from the background (Android 14+): the persisted intent becomes
 *   "Broadcast interrupted, tap to resume". A tap within [RESUME_WINDOW_MS] resumes; later it opens the preview.
 * - A phone call takes the mic: live continues with the camera; the mic returns by itself when the call ends unless
 *   the user had muted it.
 */
internal sealed class LiveEvent {
    data class UserStart(val intent: LiveIntent, val nowMs: Long) : LiveEvent()
    data object ToggleMute : LiveEvent()
    data class SetReturn(val on: Boolean) : LiveEvent()
    data object StopAsk : LiveEvent()
    data object StopCancel : LiveEvent()
    /** In-app hold-to-stop or the notification's confirm: live only, the ISO keeps recording if it was. */
    data object StopLiveConfirmed : LiveEvent()
    /** The ISO's own stop. */
    data object StopIso : LiveEvent()
    /** Storage safety floor crossed during an active take. */
    data object IsoStorageFull : LiveEvent()
    /** The requested ISO could not be opened; preserve a live leg, otherwise end and release the service. */
    data class IsoStartFailed(val reason: String) : LiveEvent()
    /** The in-app "Stop all". */
    data object StopAll : LiveEvent()
    /** The persistent notification was swiped away: re-post it, nothing stops. */
    data object NotificationDismissed : LiveEvent()
    data object CallStarted : LiveEvent()
    data object CallEnded : LiveEvent()
    /**
     * Android is switching the phone off (ACTION_SHUTDOWN): the only end the app does not choose and cannot avoid.
     * Close the ISO first (each ~1 s fragment is already on disk), then live, and record why: [batteryLow] = the
     * battery was nearly empty and not charging (the phone died), else the phone was switched off.
     */
    data class PhoneShutdown(val batteryLow: Boolean) : LiveEvent()
    /**
     * Process (re)started with a persisted intent and the previous exit's reason. [rebootedSince]: the phone booted
     * after the broadcast was last alive; with a nearly empty battery stored in the intent, the phone died of it.
     */
    data class Restored(val intent: LiveIntent, val exit: ExitKind, val rebootedSince: Boolean = false) : LiveEvent()
    /** The "tap to resume" tap; [wallNowMs] decides whether it resumes or opens the preview. */
    data class ResumeTap(val nowMs: Long, val wallNowMs: Long) : LiveEvent()
    data object OpenInterruptedPreview : LiveEvent()
    /**
     * The live leg's supervisor state changed (held for a person, session lost, sign-in needed). Information for the
     * person only: it never stops the ISO, never stops live, never clears the intent. [signInWhileLost]: the refresh
     * token was refused AND the engine session is gone, so nothing can send until they sign in — the audible alert,
     * tap to sign in and straight back to live with the same destination.
     */
    data class SessionNotice(val held: Boolean, val signInWhileLost: Boolean) : LiveEvent()
}

internal enum class ExitKind { USER_REQUESTED, OTHER }

/** Shown once at the next launch. */
/** INTERRUPTED: the process was lost and the person tapped "interrupted" too late to resume (lead: they must see it
 *  ended, not only "Not live"). */
internal enum class Outcome { STOPPED_BY_YOU, ENDED_BATTERY, INTERRUPTED, ISO_FAILED,
    /** The phone was switched off while live (Android's shutdown seen, battery not empty). */
    PHONE_OFF }

internal sealed class LiveEffect {
    data class Persist(val intent: LiveIntent) : LiveEffect()
    data object ClearIntent : LiveEffect()
    /** Post (true) or cancel (false) the audible "Sign in to keep sending" alert. */
    data class SignInAlert(val on: Boolean) : LiveEffect()
    data class StartMedia(val intent: LiveIntent) : LiveEffect()
    data object StopLive : LiveEffect()
    data object StopIso : LiveEffect()
    /** Persist the reason and post the standalone alert after service teardown when terminal. */
    data class IsoFailure(val reason: String, val terminal: Boolean = false, val storageFull: Boolean = false) : LiveEffect()
    data class MicLive(val on: Boolean) : LiveEffect()
    data class ReturnLive(val on: Boolean) : LiveEffect()
    data class Cue(val cue: LiveCue) : LiveEffect()
    data class PostInterrupted(val isoOnly: Boolean = false) : LiveEffect()
    data object CancelInterrupted : LiveEffect()
    data class OpenPreview(val intent: LiveIntent) : LiveEffect()
    /** The service writes it with the broadcast's own facts (start, ever sent, failure): [OutcomeRecord]. */
    data class RecordOutcome(val outcome: Outcome, val failure: String? = null) : LiveEffect()
    /** The ending of a broadcast whose process is gone, from its persisted intent (ended when last alive). */
    data class RecordInterrupted(val intent: LiveIntent) : LiveEffect()
    data object Locks : LiveEffect()
    data object ReleaseLocks : LiveEffect()
    data object Notify : LiveEffect()
    data object StopService : LiveEffect()
}

internal enum class LiveCue { MIC_IN_CALL, MIC_BACK, CALL_ENDED_STILL_MUTED, LIVE_STOPPED_ISO_CONTINUES }

internal sealed class LiveMode {
    data object Idle : LiveMode()
    /** [live] sending to the engine, [iso] recording locally; at least one is true. */
    data class Running(val intent: LiveIntent, val sinceMs: Long, val live: Boolean, val iso: Boolean) : LiveMode()
    /** Persisted intent after a kill: waiting for the tap. */
    data class Interrupted(val intent: LiveIntent) : LiveMode()
    data class Ended(val outcome: Outcome) : LiveMode()
}

internal class LiveController {
    companion object {
        const val RESUME_WINDOW_MS = 5 * 60_000L
        /** An ISO-only interruption or an expired tap opens preview without starting capture. */
        fun resumeOpensPreview(intent: LiveIntent, wallNowMs: Long) =
            !intent.sending || wallNowMs - intent.aliveAtMs > RESUME_WINDOW_MS
    }

    var mode: LiveMode = LiveMode.Idle
        private set
    var muted = false
        private set
    var inCall = false
        private set
    var confirmingStop = false
        private set
    private var signInAlerted = false

    private val running get() = mode as? LiveMode.Running

    /** The mic is actually sent: wanted, live, not muted, not taken by a call. */
    val micSending: Boolean get() = running?.let { it.live && it.intent.mic } == true && !muted && !inCall

    fun on(e: LiveEvent): List<LiveEffect> = when (e) {
        is LiveEvent.UserStart -> start(e.intent, e.nowMs)
        LiveEvent.OpenInterruptedPreview -> (mode as? LiveMode.Interrupted)?.let {
            mode = LiveMode.Idle
            listOf(LiveEffect.CancelInterrupted, LiveEffect.ClearIntent,
                LiveEffect.RecordInterrupted(it.intent), LiveEffect.StopService)
        } ?: emptyList()
        is LiveEvent.ResumeTap -> (mode as? LiveMode.Interrupted)?.let {
            // Stop live can leave an ISO take running. An interruption of that take is not consent to share again.
            if (resumeOpensPreview(it.intent, e.wallNowMs)) {
                mode = LiveMode.Idle
                listOf(LiveEffect.CancelInterrupted, LiveEffect.ClearIntent,
                    LiveEffect.RecordInterrupted(it.intent),
                    LiveEffect.OpenPreview(it.intent))
            } else listOf(LiveEffect.CancelInterrupted) + start(it.intent, e.nowMs)
        } ?: emptyList()
        is LiveEvent.SessionNotice -> if (running?.live == true) {
            val fx = mutableListOf<LiveEffect>(LiveEffect.Notify)
            if (e.signInWhileLost != signInAlerted) { signInAlerted = e.signInWhileLost; fx += LiveEffect.SignInAlert(e.signInWhileLost) }
            fx
        } else emptyList()
        LiveEvent.ToggleMute -> if (running?.let { it.live && it.intent.mic } == true) {
            muted = !muted
            listOf(LiveEffect.MicLive(micSending), LiveEffect.Notify)
        } else emptyList()
        is LiveEvent.SetReturn -> running?.takeIf { it.live && it.intent.returnOn != e.on }?.let { r ->
            val next = r.copy(intent = r.intent.copy(returnOn = e.on, iso = r.iso, sending = r.live))
            mode = next
            listOf(LiveEffect.ReturnLive(e.on), LiveEffect.Persist(next.intent), LiveEffect.Notify)
        } ?: emptyList()
        LiveEvent.StopAsk -> if (running?.live == true) { confirmingStop = true; listOf(LiveEffect.Notify) } else emptyList()
        LiveEvent.StopCancel -> if (confirmingStop) { confirmingStop = false; listOf(LiveEffect.Notify) } else emptyList()
        LiveEvent.StopLiveConfirmed -> stopParts(live = true, iso = false)
        LiveEvent.StopIso -> stopParts(live = false, iso = true)
        LiveEvent.IsoStorageFull -> isoStorageFull()
        is LiveEvent.IsoStartFailed -> isoStartFailed(e.reason)
        LiveEvent.StopAll -> stopParts(live = true, iso = true)
        LiveEvent.NotificationDismissed -> if (running != null) listOf(LiveEffect.Notify) else emptyList()
        LiveEvent.CallStarted -> if (!inCall) {
            inCall = true
            if (running?.live == true) listOf(LiveEffect.MicLive(false), LiveEffect.Cue(LiveCue.MIC_IN_CALL), LiveEffect.Notify)
            else emptyList()
        } else emptyList()
        LiveEvent.CallEnded -> if (inCall) {
            inCall = false
            val r = running
            when {
                r == null || !r.live || !r.intent.mic -> emptyList()
                muted -> listOf(LiveEffect.Cue(LiveCue.CALL_ENDED_STILL_MUTED), LiveEffect.Notify)
                else -> listOf(LiveEffect.MicLive(true), LiveEffect.Cue(LiveCue.MIC_BACK), LiveEffect.Notify)
            }
        } else emptyList()
        is LiveEvent.PhoneShutdown -> running?.let { r ->
            val outcome = if (e.batteryLow) Outcome.ENDED_BATTERY else Outcome.PHONE_OFF
            mode = LiveMode.Ended(outcome)
            reset()
            buildList {
                if (r.iso) add(LiveEffect.StopIso)
                 if (r.live) {
                     add(LiveEffect.StopLive)
                     clearSignInAlert()?.let { add(it) }
                 }
                addAll(listOf(LiveEffect.ClearIntent, LiveEffect.RecordOutcome(outcome), LiveEffect.ReleaseLocks, LiveEffect.StopService))
            }
        } ?: emptyList()
        is LiveEvent.Restored -> if (mode == LiveMode.Idle) when {
            e.exit == ExitKind.USER_REQUESTED -> { mode = LiveMode.Ended(Outcome.STOPPED_BY_YOU); listOf(LiveEffect.ClearIntent, LiveEffect.RecordOutcome(Outcome.STOPPED_BY_YOU)) }
            // Inferred battery death (lead): the phone rebooted since, and the last stored level was nearly empty
            // and unplugged. Anything else stays "interrupted": never "battery" on a guess.
            e.rebootedSince && e.intent.diedFlat() -> {
                mode = LiveMode.Ended(Outcome.ENDED_BATTERY)
                listOf(LiveEffect.ClearIntent, LiveEffect.RecordOutcome(Outcome.ENDED_BATTERY))
            }
            else -> {
                mode = LiveMode.Interrupted(e.intent)
                listOf(LiveEffect.PostInterrupted(isoOnly = !e.intent.sending && e.intent.iso))
            }
        } else emptyList()
    }

    private fun reset() { confirmingStop = false; muted = false }

    private fun clearSignInAlert(): LiveEffect.SignInAlert? {
        if (!signInAlerted) return null
        signInAlerted = false
        return LiveEffect.SignInAlert(false)
    }

    private fun start(intent: LiveIntent, nowMs: Long): List<LiveEffect> {
        if (running != null) return emptyList()
        mode = LiveMode.Running(intent, nowMs, live = true, iso = intent.iso)
        reset()
        return listOf(LiveEffect.Persist(intent), LiveEffect.Locks, LiveEffect.StartMedia(intent),
            LiveEffect.MicLive(micSending), LiveEffect.Notify)
    }

    private fun stopParts(live: Boolean, iso: Boolean): List<LiveEffect> {
        val r = running
        if (r == null) {
            // Stop on an interrupted broadcast: forget it.
            if (mode !is LiveMode.Interrupted) return emptyList()
            mode = LiveMode.Ended(Outcome.STOPPED_BY_YOU)
            return listOf(LiveEffect.ClearIntent, LiveEffect.CancelInterrupted, LiveEffect.RecordOutcome(Outcome.STOPPED_BY_YOU))
        }
        val stopLive = live && r.live
        val stopIso = iso && r.iso
        if (!stopLive && !stopIso) return emptyList()
        confirmingStop = false
        val next = r.copy(live = r.live && !stopLive, iso = r.iso && !stopIso)
        return buildList {
            if (stopLive) {
                add(LiveEffect.StopLive)
                clearSignInAlert()?.let { add(it) }
            }
            if (stopIso) add(LiveEffect.StopIso)
            if (next.live || next.iso) {
                mode = next
                val persisted = r.intent.copy(iso = next.iso, sending = next.live)
                add(LiveEffect.Persist(persisted))
                if (stopLive && next.iso) add(LiveEffect.Cue(LiveCue.LIVE_STOPPED_ISO_CONTINUES))
                add(LiveEffect.Notify)
            } else {
                mode = LiveMode.Ended(Outcome.STOPPED_BY_YOU)
                reset()
                addAll(listOf(LiveEffect.ClearIntent, LiveEffect.RecordOutcome(Outcome.STOPPED_BY_YOU),
                    LiveEffect.ReleaseLocks, LiveEffect.StopService))
            }
        }
    }

    private fun isoStartFailed(reason: String): List<LiveEffect> {
        val r = running ?: return emptyList()
        if (!r.iso) return emptyList()
        val next = r.copy(iso = false)
        return buildList {
            add(LiveEffect.StopIso)
            add(LiveEffect.IsoFailure(reason, terminal = !next.live))
            if (next.live) {
                mode = next
                add(LiveEffect.Persist(r.intent.copy(iso = false, sending = next.live)))
                add(LiveEffect.RecordOutcome(Outcome.ISO_FAILED, reason))
                add(LiveEffect.Notify)
            } else {
                mode = LiveMode.Ended(Outcome.ISO_FAILED)
                reset()
                add(LiveEffect.ClearIntent)
                add(LiveEffect.RecordOutcome(Outcome.ISO_FAILED, reason))
                add(LiveEffect.ReleaseLocks)
                add(LiveEffect.StopService)
            }
        }
    }

    /** The rig detached the take at the capacity boundary. Finalization is asynchronous. */
    private fun isoStorageFull(): List<LiveEffect> {
        val r = running ?: return emptyList()
        if (!r.iso) return emptyList()
        val reason = "Not enough free space for the ISO"
        val next = r.copy(iso = false)
        return buildList {
            add(LiveEffect.IsoFailure(reason, terminal = !next.live, storageFull = true))
            add(LiveEffect.StopIso) // Idempotent for LiveRig.
            if (next.live) {
                mode = next
                add(LiveEffect.Persist(r.intent.copy(iso = false, sending = true)))
                add(LiveEffect.RecordOutcome(Outcome.ISO_FAILED, reason))
                add(LiveEffect.Notify)
            } else {
                mode = LiveMode.Ended(Outcome.ISO_FAILED)
                reset()
                add(LiveEffect.ClearIntent)
                add(LiveEffect.RecordOutcome(Outcome.ISO_FAILED, reason))
                add(LiveEffect.ReleaseLocks)
                add(LiveEffect.StopService)
            }
        }
    }
}
