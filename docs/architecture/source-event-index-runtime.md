# Indexed visual selection (#544) — R3 design

The optional visual branch in `RuntimeReader::sample_matching` scans up to
64 × 256 retained events per tick. It must not rebuild the index on the
compositor, wait on the observation worker, or choose a winner using arrival
time. Wrong-epoch overlays and additional queue loss are the principal risks.

## Publication and ownership

Use the existing bounded observation worker and generation-owned slot. Build
one `SourceEventIndex` on that worker from the same tracker revision as the
diagnostics. Its key-ordered evidence slice replaces the snapshot vector;
there is no second deep copy or second slot to synchronize. Bound each build
by 256 events, 769 candidate positions and an estimated 4 MiB including
scratch. The builder sweeps changed leaves; selection binary-searches one
immutable segment table. No extra threads, queues or locks. The existing
snapshot lifetime still applies, including the possibility of last release
on a reader. This is not an allocation-free compositor: maps and visual
projection remain. The extra retained segment table is one contiguous vector.

For empty or over-budget evidence retain the ordinary bounded evidence slice
but no winner table. Never scan on the tick as a fallback. Refusal suppresses
only the optional visual, not the underlying evidence or independent API and
break queries. A normal later revision can rebuild; actual tracker and queue
loss still latch degradation. Do not expand the tracker or queue limits.

## Selection and falsification

Use actual presented nanoseconds and the source and service epoch validated by
the context. Preserve the before/after generation checks and disabled-visual
path. No change to overlay policy, API projection, scheduling or automation.
Compare indexed selection to the old ranking in tests. Check over-budget
suppression without evidence loss, immutable revisions, backwards seeks and
mismatched epochs. Exercise the 64-source compositor at maximum retention,
then with a stalled publication, full queue, retained snapshots and concurrent
rejections. Require exact frame count and integer PTS; record timing as
observations, not a real-time SLA. Rollback is reverting the integration;
there is no persisted format change.
