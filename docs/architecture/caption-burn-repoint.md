# Burn-in text selection and breakaway (#784, R3)

The router currently validates a selected picture against its current source
store but a re-pointed layer can still hold the previous store. Replacing B
under the same name can therefore make A display retired B text while B shows
its replacement, even if both stores number their first generation 1. Reading
the generation again inside the adapter also risks sampling a later epoch.

Use one burn adapter per live source store, with target-to-source routes by
name only. Apply a single registry snapshot, then queued patches. A replaced
target resumes its own identity route as today; other layers routed to the
replaced source resolve the new store. Remove dangling routes on deletion;
re-adding a source does not silently reconnect a removed breakaway. Drop all
retired adapters. Resolve at the selected generation and media time in the
same store lookup. Cache both absence and a bounded projection only within
that call. Each store represents one selected track and the projection is
always the burn text bound. Never share by text equality or across ticks.

The map returned each tick is the complete display, not a delta: no old latch
can cross a seam. Clone bounded lines only for owned output rows. Keep at
most one transient bounded cue per sampled source, no history, new queue,
lock or wait. Count truncation per source publish sequence, not per copy on
the wall. Apply the existing #430 inspection and retained-byte limits. The
existing pending-patch bound and latest-wins policy remain. A substituted
picture uses its actual source time; skipped samples do not replay expired
cues. The later HLS consumer has its own cursor and retry contract; do not
reuse this projection for different slot watermarks or a later store peek.

Test 32 layers under repeated store replacement, held frames, absence and
wrong generation. Require one lookup per compatible group, immediate release
of retired router references and exact displayed text. The registry itself
retains its previous snapshot for one publication. Revert the router change to roll
back; no persisted format or control-plane change.
