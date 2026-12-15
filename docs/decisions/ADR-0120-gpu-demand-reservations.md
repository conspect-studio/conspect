# ADR-0120: GPU demand reservations require measured stage evidence

- **Status:** Proposed; enforcement blocked on supported-host evidence.
- **Issue:** [#791](https://github.com/conspect-studio/conspect/issues/791), under [#768](https://github.com/conspect-studio/conspect/issues/768).
- **Date:** 2026-12-15.

## Context

Startup and live decode placement in `multiview-cli/src/pipeline.rs` build a
`PipelineDemand` with one canvas-sized decode for each tile, one composite, one
encode, and zero predicted pool bytes. Both use the permissive
`CostBudget::new(100_000.0, 100_000.0, 100_000.0)`. `placement.rs` repeats that
budget for controller candidates and shadows decode only. This is not a measured
reservation ledger: repeated source decodes, auxiliary work, warm encoders,
transfer, allocations, and concurrent mutations are not represented.

`multiview-hal::PerfClass` provides finite per-device stage priors, while
`LoadSource::device_perf` exposes optional static signals. Those priors are not
measured throughput calibration. Existing live load and self-share probes report
some engine utilization and memory, but not per-stage observed work sufficient
to claim safe reservations. In particular, issue #768 requires same-host paired
resource and continuity evidence, including supported #56 hosts.

## Decision

Do not turn the permissive placeholder into an enforcement gate from synthetic
numbers or uncalibrated device-name tables. Keep current placement behaviour
unchanged until the evidence gate below passes. Use finite `PerfClass` ceilings
only as priors for shadow evaluation; label the source and unknowns, and do not
call them measured reservations.

The next implementation must derive one deterministic demand snapshot from
active and warming workers, keyed by stable device identity and stage. Count
distinct source resolution/rate pairs, all encode keys and auxiliary/preview
work, transfer, and pool footprint. Reconcile changes transactionally: reserve
before open, commit only after successful open, and release on every failed open,
cancel, reset, and teardown. Concurrent admissions must serialize or use an
atomic compare-and-reserve operation. Unknown capacity must have an explicit
policy; unknown is never zero. Shadow the complete decision before any gate can
reject work. Program remains mandatory; shed optional work first.

These admission and worker-lifecycle changes can alter whether the program
continues to produce frames and how workers interact with device state. Treat
them as R3. They must not run on the output clock, await clients, or add an
unbounded queue. Keep output timestamps on the existing rational tick counter.

## Validation and rollout

1. Add pure deterministic tests for zero, one, and two heterogeneous devices;
   distinct versus duplicated sources; active and warming encoders; concurrent
   add races at session and VRAM limits; failed opens; reset; and teardown.
   Assert reservations neither double-charge nor leak, rejection reasons match
   worker outcomes, optional work sheds before Program, and #84/#86 constraints
   remain true.
2. Run fault-injection chaos/soak tests for admission races, open failure,
   device loss, route churn, and teardown. Assert one correctly stamped output
   frame per tick, bounded isolation, and no Program loss.
3. On supported #56 hardware, collect same-build/config before-and-after
   evidence per #768: per-stage predicted and observed throughput, GPU engine
   use, VRAM, sessions, transfer, latency, output gaps, content, and quality.
   Mark unavailable measures unknown; do not infer them from a mock.
4. Roll out shadow-only first. Enable enforcement only after paired evidence
   and independent review; retain a config rollback to legacy policy.

## Blocker

This environment has no `nvidia-smi`, `rocm-smi`, or `intel_gpu_top` command.
There is no supported #56 GPU host evidence in this worktree. Therefore this
change does not implement measured reservations or satisfy #791 acceptance. The
ticket must remain open until the host campaign and paired #768 evidence exist.

## Consequences

- Current permissive admission remains, including its documented risk; this
  note does not claim that placement is safe for arbitrary workloads.
- Existing finite performance classes remain estimates, not measurements.
- Enforcement is explicitly blocked rather than silently justified by mock
  tests or a placeholder budget.
- This note changes no runtime behavior, output-clock path, or isolation policy.
