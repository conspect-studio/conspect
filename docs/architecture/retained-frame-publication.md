# Frame history publication (#781, R3)

Before code: keep the existing immutable RCU ring. Change only the writer's
construction of a candidate snapshot. Recompute survivors on each attempt,
using the same sampled watermark, original tail for timeline transitions,
and strict backwards-stamp reanchor. Filter by sequence even if not ordered
(the slot sequence wraps); preserve relative order and retain equality.
When all 256 entries survive, exclude the oldest before cloning: reserve
one place for the incoming picture. Never overwrite storage owned by a
reader. No new locks, waits, timestamps or changes to selection, source time,
last-good or preview logic. Revert by restoring clone, retain, push, drain.

Compare to that exact model through future stamps, resets and held old
readers. Count RingEntry clones (one frame Arc each) and allocations and
time publication over 64 sources, including empty, paced, full and watermark
catch-up. Keep the change only if the paired runs show a resource benefit.

## Paired results (#768)

Linux shared host, Rust 1.99.1 debug test profile. Twelve alternating
process pairs running `publication_cost_across_64_sources` alone. Baseline
`5e2c27b8f` plus identical probe fails the final assertion with 24512 excess
clones after reporting all four cases. Single writer sweeps 64 stores per
round with a prebuilt shared frame. Clear before empty; latch the newest
of two before paced; no latch at full capacity; latch newest of 256 for
catch-up. Setup, latching and result checks outside measured publication.

| Case (publishes) | Allocation requests | Requested bytes | Ring Arc clones | p50 / p99 / p99.9 (µs) |
| --- | ---: | ---: | ---: | ---: |
| Empty (4096) | 8192 → 8192 | 1343488 → 458752 | 4096 → 4096 | 1.85 / 6.26 / 17.25 → 2.55 / 6.22 / 14.20 |
| Paced (4096) | 8192 → 8192 | 753664 → 753664 | 12288 → 8192 | 2.04 / 2.29 / 12.75 → 1.96 / 4.97 / 11.23 |
| Full (4096) | 12288 → 8192 | 226656256 → 75661312 | 1052672 → 1048576 | 26.04 / 56.44 / 69.72 → 21.83 / 38.41 / 55.38 |
| Catch-up (64) | 128 → 128 | 1182208 → 11776 | 16448 → 128 | 29.74 / 41.37 / 41.37 → 12.28 / 17.79 / 17.79 |

Counts identical across runs; each entry clone includes one frame Arc
increment, excluding unchanged slot/caller clones. Times are medians of
per-process percentiles (both upper catch-up ranks are maxima). Empty p50
and paced p99 regressed; the benefit is bounded metadata and fewer clones,
not universal speed. No pixel data copied. Whole-process `wait4` CPU
0.623 → 0.540 core-seconds including fills and baseline failure, zero block
I/O. Median peak RSS/PSS at 5 ms intervals 8694/7041.5 → 7292/5672.5 KiB;
two threads, one runnable, one harness clone per separate syscall trace.
No network/GPU; actual output gaps and skew unknown.

The independent 4096-step model verifies full ring contents, selected frame,
source time and watermark at each step, with duplicate and future stamps,
eight held full snapshots, PTS resets and backwards reconnects. Existing
concurrent publication and forced stale-reader interleaving tests also pass.
