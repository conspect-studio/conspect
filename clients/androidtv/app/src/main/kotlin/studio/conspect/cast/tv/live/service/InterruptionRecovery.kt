package studio.conspect.cast.tv.live.service

/** The live process supplies this at bind time, before a replacement can become current. */
internal data class WatchdogBinding(val id: String, val startedAtMs: Long) {
    fun matches(intent: LiveIntent): Boolean = intent.watchId == id && intent.startedAtMs == startedAtMs

    companion object {
        fun from(intent: LiveIntent): WatchdogBinding? = intent.watchId?.let { WatchdogBinding(it, intent.startedAtMs) }
    }
}

internal sealed interface RecoveryEffect {
    data class Record(val record: OutcomeRecord) : RecoveryEffect
    data class Post(val isoOnly: Boolean) : RecoveryEffect
    data object Cancel : RecoveryEffect
}

/** Runs outcome and notification effects in the same critical section as the intent check. */
internal object InterruptionRecovery {
    fun restore(store: LiveIntentStore, matches: (LiveIntent) -> Boolean, exit: ExitKind, bootedAtMs: Long,
        effect: (RecoveryEffect) -> Unit): Boolean = store.withCurrent(matches) { intent, clear ->
        for (fx in LiveController().on(LiveEvent.Restored(intent, exit, rebootedSince = bootedAtMs > intent.aliveAtMs))) {
            when (fx) {
                LiveEffect.ClearIntent -> clear()
                is LiveEffect.RecordOutcome -> effect(RecoveryEffect.Record(
                    OutcomeRecord.afterDeath(fx.outcome, intent, intent.aliveAtMs)))
                is LiveEffect.PostInterrupted -> effect(RecoveryEffect.Post(fx.isoOnly))
                else -> {}
            }
        }
    }

    fun correct(store: LiveIntentStore, binding: WatchdogBinding, effect: (RecoveryEffect) -> Unit): Boolean =
        store.withCurrent(binding::matches) { intent, clear ->
            clear()
            effect(RecoveryEffect.Record(OutcomeRecord.afterDeath(Outcome.STOPPED_BY_YOU, intent, intent.aliveAtMs)))
            effect(RecoveryEffect.Cancel)
        }
}
