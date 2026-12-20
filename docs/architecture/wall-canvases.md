# Monitor wall canvases (#799, R3)

Before implementation: the optional wall stays warm while enabled. Discovery
and the first subscriber need a registered rendition with a real initial RAP;
no viewer poll or pause. Encoder cadence, PTS, geometry and dependency fencing
must not depend on picture reuse. Leave Program and Clean untouched.

Use two worker-local NV12 Arcs, at most 2 × 1920 × 1088 × 3/2 bytes of
pixel storage. Rotate after each compose. Only mutate through `Arc::get_mut`;
if pinned, abandon the worker's reference and replace it without waiting.
Earlier viewers retain immutable snapshots just as today. Never retain source
frames between ticks. For each canvas remember the ordered publication IDs
of the last grid (including missing cells); compare only within one layout
and factory. Unknown identity always misses. A complete match skips scaling,
not encoding. Any change rebuilds from black, including emptied cells. No
per-cell partial invalidation. Discard caches across retirement and failure.

Check against fresh composition under long-held pictures, source loss,
replacement and layout edits. Measure allocation traffic and timing for
held and unheld cases. Exercise real encoder fan-out and existing isolated
clock chaos. Roll back to the current fresh canvas per tick if needed.

## Local evidence

Eight alternating Linux debug pairs, `multiview-cli` library with
`moq-output,gpl-codecs`, test `canvases_reuse` alone. Compare the old
`compose(...).map(Arc::new)` path at `0e380a367` with the new render call.
Same measured section: after four warmups retain the latest 320×90 picture
while rendering 512 unchanged two-cell walls (one 64×36 input, one missing).
1536 allocations / 22188032 requested bytes → zero in every pair; median
batch time 1011.38 → 1.03 ms. Not an encoder or end-to-end timing.

Whole test process including fresh oracle, 1024 edits/holds and initialisation:
median CPU 2.793 → 1.506 core-seconds (`wait4`); median peak RSS/PSS
80144/75524.5 → 80092/75380.5 KiB sampled at 10 ms, two threads. Baseline
fails the allocation assertion after measurement; candidate also exercises
16 moving pictures without render allocation. Full NV12 and tag equality
through churn including blackouts, held-old pixels and layout replacements.

Separate wall-run rehearsal: missing encoder, eleven fenced iterations,
factory replacement with real x264 open and encode, injected encode error,
eleven more fenced iterations, second successful replacement. Source edits
while disabled do not restart rendering. Six total render calls over 28
iterations. Existing native two-subscriber registration/retirement test and
wedged/panicking worker clock checks pass. No viewer-count performance or
join-time inference: zero/one/many subscriber measurements and production
output continuity remain outstanding.

## Warm join follow-up (#799, R3)

The late-join probe failed before implementation: after draining startup,
the first registry lease was not an H.264 IDR. A newly attached queue has
not lost anything, so ordinary recovery-after-loss does not protect this
boundary. Do not rely on downstream players discarding deltas.

Design: arm one bit per new wall peer only (reserved range + output and
bus identities). Skip pre-IDR packets before cloning or queue admission,
using the native Annex B parser once per offered window when needed. No
synthetic losses or viewer-triggered keyframes. Let the normal queue handle
errors and losses thereafter. No locks, sleeps, new queues or changes to
existing subscribers, Program or Clean. Compare late joins at capacity
with an idle wall and one subscriber, including retirement. Rollback by
removing the peer-start gate.

### Local viewer trials

Run the `monitor_wall::tests::viewer_load` cases separately in the native
debug library test binary (`moq-output,gpl-codecs`). Twelve alternating
fresh/reuse process pairs per row, same join gate on both sides to isolate
canvas cost. Actual x264 320×90 static two-cell wall, 25 fps media time,
startup pumped before attaching, 50 further offers, no wall-clock pacing.
Medians; CPU by `wait4` includes process startup; Rust allocations count
only the 50-iteration render/encode/pump/drain loop, excluding native malloc.

| Viewers | CPU ms | Allocations | Requested bytes | Ready ms | Last viewer first IDR ms |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 0 | 257.69 → 147.67 | 404 → 257 | 2220218 → 96754 | 11.51 → 12.97 | n/a |
| 1 | 244.26 → 141.54 | 498 → 351 | 2231671 → 108207 | 12.21 → 9.99 | 60.37 → 12.86 |
| 16 | 242.18 → 151.26 | 1895 → 1748 | 2381002 → 257538 | 14.68 → 12.99 | 58.81 → 13.09 |

Ready includes first compose, encoder opening and verified startup RAP.
Idle readiness regressed. Peak PSS medians sampled every 4 ms (KiB):
81267 → 80800, 80722.5 → 83851.5, 80848.5 → 81191. No uniform memory win.
Exactly one registration and encoder session per scenario, even idle.
Every joining peer first received a parsed IDR at tick 25, then contiguous
PTS through 50, and observed producer end on retirement. Join milliseconds
are compute time from attachment start, **not** playback latency: the wait
spans one second of media here. A separate stalled viewer plus 16 staggered
rejoins preserved all 401 established-peer PTS. These local subscriptions
do not measure network playback or production clock continuity.
