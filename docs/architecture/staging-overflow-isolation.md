# StagingOverflow isolation and bounded demand stop (issue #663)

Status: implemented. Class R3 (invariants #1 and #10).

## Incidents
mda001, 2026-11-30: 19:39:02Z (build 867b29a8e) and 22:44:32.987Z (build 1f38d4017) both logged
`fatal encoded-output consumer failure error=output dispatch: StagingOverflow`, then a teardown
(`cause=Fatal`) that overran the 2000 ms exit bound (`demand-stop-all` 1982 ms), then a systemd
restart: a few seconds of full engine outage. At 22:44:32.97 all AAC encoders closed together.

## Cause
`RenditionDispatcher` stages encoded packets per base stage (`MAX_STAGED_WINDOWS` 16,
`MAX_STAGED_PACKETS` 512, `MAX_STAGED_BYTES` 16 MiB, plus the same packet/byte budget globally).
A base window only closes when EVERY live base stage (video keys and audio tracks) has proven its
watermark. If one stage stalls (AAC encoder backlog, a host CPU stall during a build, a source
discontinuity burst) the others keep staging until a cap trips. `dispatch` answered every non-
`Admission` error with `fail()` + `delivery.abort()`; `consumer_main` propagated it as
`PipelineError::Output{dispatch}`; the live run armed the #309 exit watchdog. One stalled stage
therefore killed the engine and every sibling output: a violation of invariant #10 (bounded queues
drop, never grow, never take down the engine). Overflow is a stall symptom, not a broken invariant.

## Policy
1. `StagingOverflow` (event admission, global budget, per-stage caps) sheds: all base stages' staged
   windows are dropped, the global budget is reset, every binding gets `report_loss` (flushes its
   backlog and requires a fresh strict RAP, so no output ever carries a torn GOP), and the window
   cursor is resynced to the earliest window the live stages can still produce (when all stages have a
   watermark) so later packets are not `LatePacket`. The dispatcher is NOT marked failed.
2. Counted (`DispatchCounters::staging_sheds`), logged at `warn` at most once a second.
   Recovery is automatic: the next RAP re-opens each output.
3. `DispatchError::is_contained()` (`Admission`, `StagingOverflow`) is what the consumer tolerates.
   Genuine invariant breaks (`InvalidEvent`, `LatePacket`, `WatermarkReversed`, `MissingDts`,
   `PacketReference`, `WatchdogExpired`, config) stay fatal.
4. Dynamic (live-routed) keys already fail alone; unchanged.

## Follow-up: permanently stalled stage escalation (adversarial review of #668)
Defects found in the first shed policy: a stage that sends NO events (wedged AAC encoder) never set
`first_unproved`, so the stage watchdog never tripped and `shed()` fired forever, re-gating every healthy
output to a RAP each time (a storm); `report_loss` hit every binding even with no lost data; the resume
cursor was not bounded by the tick counter; `staging_sheds` raised no alarm; the gap-discard reused
`dropped_pending`.

1. **No-progress detach (independent of events).** At each shed the stages that had not proven the cursor
   window are the blockers; each counts `blocked_sheds` and `blocked_since` (reset whenever a window
   closes). A base AUDIO stage blocking `STAGE_SHED_LIMIT` (5) consecutive sheds or `STAGE_DEADLINE` (2 s)
   is **detached**: marked finished/absent exactly like a retired key, its staging released, later packets
   dropped and counted. The remaining stages close windows without it, so outputs lose only that audio
   stream and video keeps flowing. `watchdog()` also runs the check, so it needs no event. A
   `StageEvent::Detached` is queued (`take_stage_events`, drained by the pipeline consumer and logged) for
   the supervisor to restart that encoder. A wedged base VIDEO stage keeps the existing fatal watchdog.
2. **Targeted loss.** `report_loss` goes only to bindings whose video key(s)/audio tracks held staged
   data or belonged to the overflowing event; siblings keep their admitted queues.
3. **Resume clamp.** The resume window is capped at the tick-counter live edge + `RESUME_SLACK` (16), so a
   far-future clock on one stage cannot black out the others.
4. **Alarms.** Rate-limited `warn` on sheds and detaches; `tracing::error!` + `unexplained_sheds` for an
   overflow with no stalled stage (suspected logic fault, still contained); `detached_stages` counter.
5. **Separate counters:** `dropped_gap_windows`, `dropped_shed_packets`, `dropped_detached_packets`
   (`dropped_pending` is now only the pending-FIFO overflow).

Tests: `permanently_dead_audio_stage_is_detached_and_video_keeps_flowing` (Program ticks continue,
sheds <= 5, RAP re-gates <= 5 per output, detach within the deadline, video flows to all outputs),
`far_future_clock_stage_cannot_black_out_siblings`, `shed_preserves_data_of_bindings_that_lost_nothing`.

Review-driven hardening (cross-vendor): blocking is re-judged against the CURRENT cursor window (a stage
that has since proven it is cleared, so a healthy sibling track of a shared audio event is never
detached with the wedged one); `put` drops a packet inside a shed span BEFORE the `last_dts` lateness
test (a far-future clock that overflowed one stage cannot make its next live packet fatal); a late
`FinishAudio`/event after a detach + EOF is ignored; a detach reports loss to the readers of that stage
and drains at once; a stale base AUDIO stage is detached rather than failing the run (base video
staleness stays fatal). Tests: `in_apply_far_future_overflow_then_live_dts_is_not_fatal`,
`only_the_wedged_track_detaches_and_late_finish_audio_is_ignored`.

## Bounded teardown (19:39 overrun)
`demand.stop_all()` joined the source-demand worker unboundedly and then waited up to
`SHUTDOWN_DRAIN` (2 s) for in-flight transitions, then each rail's producers each used their own
grace. A wedged libav open could spend the whole 2 s bound. `stop_all_within(budget)` bounds the
worker join and the in-flight drain to a budget (the pipeline passes half of the time left to the
armed exit deadline); a wedged worker is detached, an in-flight start tears itself down on return
(DMD-08). Producers already detach after `min(grace, time left)`. Detached threads write only
lock-free stores and never delay exit.

## Tests
`rendition_dispatch::tests::stalled_audio_overflow_sheds_repeatedly_then_recovers` (one stage stalled
until staging overflows, repeatedly: no abort, not failed, counted, contained; windows flow again once
the stall clears). Superseded draft: `docs/design/663-staging-overflow-policy.md` (branch
docs/663-staging-overflow-design) is replaced by this note.
