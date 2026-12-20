# CPU composite worker lifetime (#416, R3)

Before code: keep a private rayon-core pool in each CPU backend's reusable
scratch. Start lazily at first parallel warmup. Fix the team size at that
first clamped fan-out (automatic ≤8, explicit ≤64); subsequent changes to
band count repartition the job, not the threads. Single-thread and small
frames bypass the pool. No global Rayon pool or additional pipeline queue.
Transient free-function callers have no owner beyond the call and still pay
startup. A failed team build returns a frame error rather than panicking.
Dropping a backend releases its pool; no borrowed frames survive a call.

Use a synchronous install with recursive joins on disjoint whole-band slices.
Keep current chroma row boundaries, coverage sentinels and one scratch slot
per band. Join both halves before inspecting results; prefer lower rows in
index order independent of completion. Catch band panics as geometry errors
before they escape the worker. No unsafe lifetime extension or channel for
borrowed tile references. The only barrier is completion of this frame's
CPU work, like today's scoped joins. No input/client waits, new cross-frame
lock, timestamp change or color math change. Overlay dispatch is separate;
#787 must not silently multiply teams per stream.

Verify OS starts over warmed frames, churn band count and dimensions, inject
worker failure followed by recovery, compare serial/parallel bytes and retain
old frames. Revert by restoring scoped dispatch. This targets thread churn,
not an allocation-free or deadline guarantee.

## Evidence

On Linux, `persistent_team_starts_only_at_warmup` holds the first serial
and four-way outputs across 256 ticks, varying 256/258 rows and 3/4/7/1
requested bands. The old dispatcher failed at 900 starts vs four expected.
`strace -f -e trace=clone,clone3` on the filtered test executable counted
901 then five successful calls respectively (including one test thread).
The non-instrumented backend in the `composite_scratch_reuse` integration
test `band_scratch_reused_after_warmup_parallel_path` also recorded five.
The injected failure test checks completion of four jobs, row-order error
precedence and reuse after a panic. Eight scratch and five tile-driven
integration cases passed. No speed or production timing claim.

## Overlay follow-up (#787, R3)

Before implementation: use one process-wide overlay team, separate from
the CPU backend to avoid putting the protected composite behind a slow
bake. Replace scoped fan-out for large rectangles, including stateless
callers. Keep the existing per-rect band geometry and worker cap (eight).
Create the team only at the first large parallel bake. Do not add a team
per routed stream. A single nonblocking admission attempt covers each
parallel rect, including startup. On contention, poison or startup failure
render the same bands serially on the caller; never wait for another bake
or queue another frame. Do not retry failed thread startup each tick.

Reuse #416's synchronous split/join with separate scratch types and error
labels. Never change the decode/blend/encode body or retain frame data in
the team. Verify actual starts, uneven and offset regions, all slots busy,
held outputs and exact Y/UV against serial. Keep the previous threshold;
revert dispatch if concurrent service suffers. No timestamp changes.

### Dense-band evidence (#768)

`dense_overlay_workers_are_bounded_across_bakes`, Linux debug test build,
eight alternating process pairs vs `50b0667c3` with the same failing budget
probe. Serial oracle, retained four-band warmup, then 64 draws alternating
four and seven bands on a 256×262 region offset into 320×288 NV12. Timed
plane copies and dispatch, not comparisons. Prewarmed decode. Every Y and
UV byte matched, including a further forced busy-team draw in the new test.

| Median per process | Scoped | Persistent |
| --- | ---: | ---: |
| Overlay starts | 356 | 8 |
| Bake p50 / max (ms) | 14.984 / 27.225 | 14.988 / 26.336 |
| CPU (core-seconds) | 9.435 | 9.442 |
| Peak RSS / PSS (KiB) | 211070 / 208827 | 211262 / 209058.5 |

Separate clone/clone3 traces: 365 → 17 successful starts including test
and eight prewarm workers. Sampled every 10 ms, peak threads/runnable 10/8
both. `wait4` includes startup, baseline assertion failure and candidate's
extra contention check; zero block I/O. No network or GPU. Allocation totals
and production gaps unknown. A first prototype sized to four initial jobs
regressed median time from 14.33 to 17.86 ms; warm to the host budget
instead. This removes thread churn, not a demonstrated latency win. A busy
stream may run slower serially; never enqueue its work on another stream.
