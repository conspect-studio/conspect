# Empty Program overlay bake (#787, R3)

Decision before implementation: after resolving live edits, watermarks,
meters, captions, events and the final draw list, return a shared reference
to the exact input canvas only for an empty list and an identical complete
output color tag. Keep the owned compositor API unchanged. Every other case
uses its current region or reference path, including conversion with no ink.
Publish auxiliary signals after either successful path. No early return from
the baker. No empty-list inference from config or the previous frame.

The risk is accidental Clean mutation or repeated frames suppressing signal
updates. Both outputs hold immutable `Arc`s as in the overlay-disabled build;
no mutable access, new queues, pool, workers, waits or changes to timing or
presentation identity. Owners may retain the existing allocation rather than
a copy until their normal release. Never infer a tick or timestamp from Arc
identity. A future pool must independently bound retention and fallback.

Exercise repeated frames with held Clean, Program and auxiliary readers,
changing faults and live clock insertion/removal. Check every empty output's
identity, both planes, signal freshness and immutability of earlier samples.
Compare mismatched tags with the existing reference. Measure empty 1080p
bakes separately from sparse and dense correctness; do not infer whole-host
capacity, worker savings or sparse pool safety from empty frames.

## Amendment before implementation: the default digital clock

The red fixture found that even with no configured overlays, Program draws
a digital clock. Do not remove it. Explicitly disable only that clock in
the empty-list fixture. Exclude alpha-bearing input from the identity path:
the existing compositor emits opaque NV12. Leave routed layouts alone: a
shared output there could pin a finite layout ring and force holds.

For actual ink, reuse output vectors via a dedicated instance of the CPU
compositor's existing nonblocking spare cache per Program baker. At most
three returned vectors per plane (about 9.3 MB at HD, 37.3 MB at UHD for
fixed geometry), plus the images held by existing consumers. Copy both
source planes in full into private storage before blending, never read a
previous frame's bytes. New sample identity per written frame. No changes
to region membership, band threads or color operations. Reference fallbacks
run before leasing. Busy or empty cache allocates as before; a busy or full
return drops storage. Verify allocation reuse on the default clock and
exact pixels with retained readers and changing inputs. Revert by returning
the Program caller to the stateless API.

## HD paired evidence (#768)

Eight alternating pairs on one shared CPU host, Rust 1.99.1 test profile,
FFmpeg + overlay. Run the CLI library test binary filtered to
`bake_plane_cost_at_hd --nocapture --test-threads=1`. Baseline `9a7a460fe`
with the new probes fails both final resource assertions as expected, after
collecting all timings. Medians below; allocation counter includes the bake
and output release, timer only the bake. Input and timing storage preallocated.

| Stage at 1920×1080 | Before | After |
| --- | ---: | ---: |
| Empty, 1024 bakes: requests / bytes | 3072 / 3185188864 | 0 / 0 |
| Empty: p50 / p99 / p99.9 (µs) | 239.35 / 268.52 / 396.39 | 0.67 / 0.71 / 8.89 |
| Digital clock, 128 bakes: requests / bytes | 40100 / 422260606 | 39867.5 / 27253499.5 |
| Digital clock: p50 / p99 / max (ms) | 6.71 / 14.03 / 25.89 | 6.69 / 14.70 / 26.65 |

Empty: 0 → 1024 shared results, avoiding 3185049600 payload bytes. The
clock still copies 3110400 bytes per frame; it saves allocations, **not**
copy bandwidth or tail latency. Wall time changes the glyphs. Nearest-rank
p99.9 is the maximum for 128 bakes. No timing threshold. Combined `wait4`
CPU 5.75 → 5.51 core-seconds, zero filesystem blocks; 10 ms sampled peak
RSS 286170 → 283262 KiB, PSS 281288.5 → 278382.5 KiB, threads 11 → 11,
runnable 9 → 9. Includes test harness and baseline assertion failure overhead.
Worker starts, live output gaps, A/V skew, device transfers and GPU use
unknown. No network path. No inference of production continuity.

Separate 2048-tick held-reader test alternates auxiliary faults, inserts and
removes 16 analog faces, and checks each output. A 256-frame changing-input
test compares both planes with the unpooled API including dense fallback;
eight retained results plus one working pair use exactly 18 plane allocations.
Stable draw caching and band scratch reuse remain separate work.
