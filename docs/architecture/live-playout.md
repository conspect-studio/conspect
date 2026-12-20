# Live input playout (#543, R3)

Before code: recover the scheduling logic from `44f0fcf84` without rebasing
its engine. Separate deterministic policy and replay from live demux wiring.
The current live stamp and six-second prebuffer remain the default. No
output-clock action, waits or configuration change in the controller stage.

One ingest owner per source holds the histogram, target and bounded counters;
no global registry, lock or retained frames. Keep at most 16384 fastest-path
samples (120 seconds at up to 120 fps plus headroom); expire oldest if full.
One peak per completed burst updates q95; an in-progress spike or missed
release raises the guard immediately. Corrections move the mapping by one
period per 25 frames outside a deadband. A skipped picture is not published.
Release two seconds ahead of its display stamp. The existing A/V mapping
check must agree with replay even for extreme signed offsets.

Before enabling a source: measure arrival at demux, not after the pacing
wait; bound packet correlation across reordering, prebuffer and reconnects;
never wait on an output or client. Use only stop-aware ingest-side waits.
Preserve normalized media PTS, metadata and the lifecycle-fenced joint
picture/anchor publication. Share the raw-offset threshold with current
anchors. Reconnect clears placement state; no previous producer may publish
late. Test against steady/late segments, source gaps, burst guard retirement,
held and dropped frames, cadence and extreme clocks. Roll back by reverting
policy selection, never by weakening the existing anchor fences.
