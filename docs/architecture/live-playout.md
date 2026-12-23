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

## Startup queue boundary (R3, before demux changes)

A bounded reader channel does not bound a consumer draining it into a
second deque for up to twelve seconds. Missing, stalled or backward video
PTS and routed subtitles can all bypass the six-second media-span exit.
Start decoding early at one read-ahead window (1024 packets, enough for
six seconds at 120 fps with 304 other slots) or after receiving 32 MiB of
compressed payload (about six seconds at 45 Mbit/s), whichever comes first.
Keep the crossing packet exactly once, including a single large keyframe:
the byte watermark is a stop-pulling trigger, not a per-packet allocation
limit. It excludes side data, decoder memory and the independent bounded
reader channel. Do not drop, block the clock, wait for EOF, or alter
subsequent packet, error or stop handling. Stress a tiny channel with many
windows of untimed packets and verify exact order through termination.

## Read-ahead queue bytes (R3, #775)

The reader channel holds 1024 packets, whatever their size. A 4K intra-only file has packets of
several MB, so one such source could queue gigabytes. Bound the bytes as well:

- **Per source:** 64 MiB. At 20 Mbit/s that is about 27 s of media, so an ordinary live source
  still reaches its live edge first.
- **All sources together:** 512 MiB. A source always keeps a floor of 8 MiB (about 11 s at
  6 Mbit/s) whatever the others hold, so one heavy source cannot starve the rest.
- **One packet always fits an empty queue,** so a picture larger than the bound still plays.

A full queue makes the reader thread wait, exactly as a full channel does today. Nothing is
dropped, so no reference picture is lost and no recovery is needed. The transport then applies its
own back-pressure. The reader wakes when the consumer pulls, and polls every 50 ms for room that
other sources free. Dropping the consumer ends the wait at once and gives the bytes back.

The output clock is not involved: only the reader and decode threads of a source touch the counts,
and neither ever waits on another source's thread. The packet limit stays. The bound counts
payload bytes, not side data, and is separate from the 32 MiB startup watermark above.

## Opt-in live HLS wiring (R3, before production code)

Set `MULTIVIEW_LIVE_BUFFER_TARGET_MS='{"news":"auto","sports":9000}'`
before opening a managed live HLS input. Exact source IDs only, fixed
2250–30000 ms or `auto` using the fetcher's opening target duration. An
absent/invalid selection, direct libav fallback, file, device or player
keeps existing pacing. Remove the selection and reopen to roll back.

Carry monotonic demux arrival beside packets through the bounded queue.
On the decode worker keep at most 128 submitted video timestamps; match by
raw PTS across reordering, consume once, use decode time on a miss. Convert
age to the current output epoch. Count only the initial prebuffer's known
video span (up to six seconds) against startup delay, never an extrapolated
live edge. No seek or startup discard. Keep publishing via the old pacer
until an epoch exists. Once selected, stop-aware waits replace, not augment,
PTS pacing. Reconnect on epoch replacement or a stalled clock rather than
publishing against a stale origin. No lock across waits; the sole submission
path remains the joint producer-fenced frame and anchor. A shrink defers
its remap until the next published picture, even without raw timestamps.
Bound diagnostics to one summary per 30 seconds per connection. Exercise
reorder, stale entries, discontinuity, stop, epoch loss, late burst and
recovery with deterministic clocks; opt-in is not fleet qualification.
