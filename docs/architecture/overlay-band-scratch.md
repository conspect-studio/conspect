# Reuse sparse overlay band storage (#787, R3)

Before implementation: extend only the Program overlay output pool. Each
stream owns eight optional band accumulators, indexed by the existing band
number; serial rectangles use slot zero. Retain at most 65536 RGBA f32
pixels per slot (1 MiB, 8 MiB total). Larger bands use the existing private
allocation without displacing a small spare. Return only successful bakes
within the capacity cap. No memory is shared with completed pictures.

Take or return with a single `try_lock`, never wait for a slot, never hold
it while drawing. A busy or poisoned slot means private storage as before.
Reset extent, origin and stride and initialize all active pixels, including
holes. Do not cache colors or pixels as content. Preserve reference fallback,
chroma alignment, primitive order, scoped joins, error and clock semantics.
#416 concerns persistent CPU composite workers; do not introduce a competing
pool or change the existing threshold. Count actual thread starts separately
from timing. Revert by omitting scratch on the pooled path.

Verify exact Y/UV against the stateless renderer across moving and overlapping
regions, changing extents, held slots and parallel bands. Check large-band
bypass and retained capacity. Compare warmed sparse allocations and latency
on identical fixtures, including an unchanged output oracle.

## Evidence (#768)

CLI `sparse_band_reuses_warmed_linear_storage`, FFmpeg + overlay test build,
Rust 1.99.1 on shared Linux. Eight alternating process pairs, `eb5055ca1`
plus the failing probe vs reuse. Measure the test body in isolation, not its
parent harness (added to prevent concurrent first-use encode memo allocations
from polluting the budget). Prewarm decode, render reference and one pooled
output; time 256 pooled 128×32 translucent rectangles, comparing both planes
after each bake. Reference fails only the final allocation assertion.

| Median | Private | Reused |
| --- | ---: | ---: |
| Requests / bytes (identical across trials) | 2304 / 16924672 | 2048 / 147456 |
| Bake p50 / p99 / max (ms) | 2.317 / 6.303 / 7.624 | 2.330 / 3.559 / 6.187 |
| Whole process CPU (core-seconds) | 5.025 | 5.074 |
| Peak RSS / PSS (KiB) | 264918 / 259271 | 264908 / 259110 |

This saves exactly one 64 KiB allocation per bake. It does not eliminate the
plane copy. Process `wait4` includes table construction and harness overhead;
zero block I/O. At 10 ms sampling, peak threads/runnable 10/8 both. No GPU
or network. No CPU or tail claim: exploratory asynchronous table startup
confounded timing (p99 7.95 → 9.90 ms before the final overwrite refinement).
Production gaps, skew and sustained throughput unknown.

Separate `strace -f -e trace=clone,clone3` runs: nine starts each (test and
eight prewarm workers), none per sparse bake. The shifting-rectangle test
passed both pinned to one CPU and unpinned. Unpinned: 138 starts, including
128 band starts (eight large rectangles × two renderers × eight workers)
plus test and background table startup. Holding every spare during two draws
did not change either plane. Persistent worker scheduling remains separate
work to coordinate with #416.
