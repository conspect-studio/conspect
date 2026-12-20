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
