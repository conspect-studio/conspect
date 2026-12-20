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
