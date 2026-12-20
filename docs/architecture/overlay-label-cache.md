# Stable tile labels (#787, R3)

Decision before code: memoize the final clipped label chip and glyphs, not
an entire tile or picture. Labels are immutable between `set_tiles` calls;
text, clip coordinates and font size come from that tile, with fixed font,
tint and backing. Invalidate every slot on replacement, including same-source
renames and moves. If label style becomes mutable, invalidate it here too.
Check layer visibility and tiny-cell admission before reuse. Preserve draw
order relative to flags, tally, meters, captions, events, clocks and the
watermark. Those layers must continue to sample and advance independently.

Use at most 64 entries per baker, 128 primitives and 16 KiB glyph payload
per entry. Never truncate the emitted list to make it cacheable. Overflow
uses the previous renderer. Cache only completed successful draws. Own a
copy so prior consumers can keep arbitrary lists across edits. No new lock,
thread, queue, scheduling or timestamp path. Revert by removing memoization
at the label call. Verify full draw-list equality against forced rebuilds
through repeated edits, hidden layers and changing audio, plus a paired
allocation probe for the isolated label workload.

## Paired evidence (#768)

Run the CLI library test binary with `stable_tile_label_work --nocapture
--test-threads=1` (Rust 1.99.1 test profile, FFmpeg and overlay). Eight
alternating pairs on a shared Linux CPU host. Baseline `46e281428` plus the
probe fails its final allocation assertion after recording the measurements.
Four 640×360 tiles with only labels enabled, one warmup and 1024 draws at
40 ms logical intervals. Every result matched the warmup list exactly.

| Median per process | Before | Cached |
| --- | ---: | ---: |
| Allocation requests | 581632 | 35840 |
| Bytes requested | 167852032 | 14739456 |
| Draw p50 / p99 / p99.9 (µs) | 2240.62 / 4669.77 / 5126.32 | 23.99 / 36.07 / 46.46 |
| CPU (core-seconds) | 2.5174 | 0.1635 |
| Sampled peak RSS / PSS (KiB) | 81702 / 74637.5 | 78556 / 71708.5 |

Allocation totals were identical within each version. Timer ends before
comparison and release; allocation count covers the full loop. Process
`wait4` includes startup and the baseline assertion failure; zero filesystem
blocks. Sampled every 5 ms, median peak threads/runnable 2/1 in both runs.
No network or GPU work. Thread starts, device transfers, actual output gaps,
skew and full bake timing are unknown. This isolates shaping and draw-list
construction, not pixel blending. Glyph masks still copy into owned lists.

A separate 512-tick test compares every primitive to a baker forced to
rebuild on every frame, with changing audio, label visibility, tile order,
geometry and text. It retains 16 old lists across edits. Boundary coverage
includes the 65th tile and over-budget payloads.
