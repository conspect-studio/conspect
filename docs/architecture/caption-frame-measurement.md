# Native caption handoff: paired CPU fixture (#784, #768)

The frame handoff eliminated the second text read, including on absent
frames. It cut measured allocation requests by 35% and requested bytes by
35%. **No tail latency or resident memory win is established.** Median p99
rose by about 5 µs and sampled median peak PSS rose by about 603 KiB.

## Comparison

12 alternating pairs on the same shared Linux CPU host, one process at a
time, same lockfile and Rust 1.99.1 test profile (debug info off, no incremental,
FFmpeg + overlay). Numbers are medians of per-process results. Count and byte
results were identical across all 12 runs of each version.

| Metric per 4096 windows | Before `6ad8f6cfa` | After `3217b2b40` |
| --- | ---: | ---: |
| Native text resolutions | 8192 | 4096 |
| Allocations / bytes requested | 55328 / 9352192 | 35872 / 6108160 |
| Stage p50 / p99 / p99.9 (µs) | 24.16 / 83.46 / 213.40 | 20.20 / 88.61 / 208.81 |
| Whole process CPU (core-seconds) | 0.2634 | 0.2520 |
| Sampled peak RSS / PSS (KiB) | 79004 / 72677.5 | 79204 / 73280 |
| Sampled peak threads / runnable | 2 / 1 | 2 / 1 |
| Input / output filesystem blocks | 0 / 0 | 0 / 0 |
| Verified slot edits / lost | 4096 / 0 | 4096 / 0 |

The after case had lower p50 in 10 pairs, p99 in only 5, p99.9 in 7 and
CPU in 8. Worst per-run p99.9 was 567 versus 550 µs. Linux `wait4` supplied
process CPU and block counts; an external observer sampled `smaps_rollup`
and task states every 5 ms, so brief peaks can be missed. Threads peaked at
two in both builds; runnable peaked at two before and one after. No network
or GPU path is exercised. Device transfer, sessions, VRAM, full tick timing,
video output gaps, fresh/repeated/slate/shed counts and A/V skew are not
measured. This is not an encoder, player, sizing or production benchmark.

## Reproduce

Run the library test `caption_frame_resource_probe` with features
`ffmpeg,overlay` and `--nocapture --test-threads=1`. Run the built test
binary directly for each measurement, excluding Cargo and compilation.
Use the same fixture on the before revision, substituting its actual public
router call `sample_selected(times)`, black-boxing the baker's `frame.clone()`,
checking the first line via `baked.get("cam")`, calling
`run.tick_presented(window, times, |_| true)` and dropping both maps before
ending the timer. Expect 4096 fallback calls rather than zero there. The
new path borrows the lines and moves the observations. Use the same timed
region and output oracles on both revisions.

One 507-byte line, one burn target and four independent eight-slot feeds.
Each 64-window cycle holds a selected picture inside the cue for 48 windows
and at its exclusive end for 16. The timer and thread allocation counter
include selection, text handoff, the burn text equality check, slot sampling
and feed offers. They exclude rendering, fixture setup, draining and checking
edits. Percentiles use nearest ranks. Confirm every watermark and exact open
and close on the 30000/1001 grid. Separate tests cover overloaded readers
(#956), delayed store changes (#958) and decoded pixel timing (#960).
