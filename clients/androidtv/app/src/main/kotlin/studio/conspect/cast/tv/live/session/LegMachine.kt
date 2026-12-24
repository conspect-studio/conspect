package studio.conspect.cast.tv.live.session

/**
 * State of one media leg (publish or play) inside an engine session (#1070). Pure and single-threaded: the owner
 * posts every [LegEvent] to one thread. The UI draws [LegState]; it never infers delivery from anything else.
 *
 * Invariants the tests pin:
 * - Only [LegState.Live] means media is flowing. Reconnecting is never shown as live.
 * - A user stop is final for this leg: no event after [LegEvent.Stop] restarts it (no auto-resume).
 * - Auth/capacity/codec/session-ended failures never fall back to another transport.
 */
internal sealed class LegState {
    data object Idle : LegState()
    data class Connecting(val transport: Transport, val attempt: Int) : LegState()
    data class Live(val transport: Transport, val sinceMs: Long) : LegState()
    data class Reconnecting(val transport: Transport, val attempt: Int, val atMs: Long) : LegState()
    data class Failed(val failure: LegFailure) : LegState()
    data object Stopped : LegState()

    val sending: Boolean get() = this is Live
    val terminal: Boolean get() = this is Failed || this is Stopped
}

internal sealed class LegEvent {
    /** The explicit local tap that starts this leg. */
    data object Start : LegEvent()
    data class Flowing(val nowMs: Long) : LegEvent()
    data class Lost(val failure: LegFailure, val nowMs: Long) : LegEvent()
    /** The retry timer for [attempt] fired. Stale timers (older attempt) are ignored. */
    data class RetryDue(val attempt: Int) : LegEvent()
    /** User stop, screen lock, background, permission revoke: all end the leg for good. */
    data object Stop : LegEvent()
}

/** Effects the owner must perform after a transition. */
internal sealed class LegEffect {
    data class Dial(val transport: Transport, val attempt: Int) : LegEffect()
    data class ScheduleRetry(val attempt: Int, val delayMs: Long) : LegEffect()
    data object Teardown : LegEffect()
}

internal class LegMachine(private val policy: TransportPolicy) {
    var state: LegState = LegState.Idle
        private set

    fun on(e: LegEvent): List<LegEffect> {
        val s = state
        if (s.terminal) return emptyList()
        return when (e) {
            LegEvent.Start -> if (s == LegState.Idle) {
                state = LegState.Connecting(policy.current, 1)
                listOf(LegEffect.Dial(policy.current, 1))
            } else emptyList()
            is LegEvent.Flowing -> when (s) {
                is LegState.Connecting -> { policy.succeeded(); state = LegState.Live(s.transport, e.nowMs); emptyList() }
                else -> emptyList()
            }
            is LegEvent.Lost -> when (s) {
                is LegState.Connecting, is LegState.Live -> lost(e)
                else -> emptyList()
            }
            is LegEvent.RetryDue -> if (s is LegState.Reconnecting && s.attempt == e.attempt) {
                state = LegState.Connecting(s.transport, s.attempt)
                listOf(LegEffect.Dial(s.transport, s.attempt))
            } else emptyList()
            LegEvent.Stop -> { state = LegState.Stopped; listOf(LegEffect.Teardown) }
        }
    }

    private fun lost(e: LegEvent.Lost): List<LegEffect> = when (val next = policy.failed(e.failure)) {
        is Next.Fail -> { state = LegState.Failed(next.failure); listOf(LegEffect.Teardown) }
        is Next.Retry -> {
            state = LegState.Reconnecting(next.transport, next.attempt, e.nowMs)
            listOf(LegEffect.Teardown, LegEffect.ScheduleRetry(next.attempt, next.delayMs))
        }
    }
}
