# Timed metadata packet admission (#778)

The demux reader currently duplicates a small payload for the journal and live
provenance gate, and copies an arbitrarily large packet before the journal
rejects it. The reader also feeds video. Avoiding this work must not transfer
pressure onto video or the output clock (invariants 1 and 10).

## Decision and limits

Borrow the libav slice only for the synchronous offer. Compare its length with
both independent limits before copying. Allocate an immutable `Arc<[u8]>` once
if at least one enabled route permits the size. Never retain the packet itself
or borrow from it after return. Offer raw evidence first, independently of live
timing trust. Preserve PID, timebase, packet PTS (not splice time), video fence,
raw clock conversion and journal receive time. Do not change the generation
bracket, discontinuity matching, automation, selected-time evidence or clock.

When the overlay feature is absent, skip only the discarded visual ranking,
timer, and row construction. Still run the live predicate, generation and
registry checks on both sides of sampling, publish fresh selected-frame
evidence, and clear stale presentation state. The API and automation need
that evidence even when the visual map has no consumer. Overlay-enabled
builds retain full projection for dynamic bindings. No new inputs to ticks.

| Payload | Journal enabled | Live | Maximum payload copies |
| --- | --- | --- | --- |
| 0–4096 | offer | offer | 1 |
| 4097–65536 | offer | degraded | 1 (0 without journal) |
| above 65536 | counted drop | degraded | 0 |

Both existing channels retain `try_send`; no lock, polling for spare capacity,
retry, new thread or backpressure protocol is introduced. A full or disconnected
journal counts one drop and cannot suppress live delivery. A rejected live offer
sets the existing coalesced degradation signal and cannot suppress the journal.
The channels have no reservation API: full queues may cost one bounded copy.
The last holder frees the shared allocation; the 32-entry live channel and
32-entry gate can never pin journal-only payloads. The journal still holds at
most 512 observations waiting for its worker. Header and source-string costs
are separate from payload copy volume.

## Verification and rollback

Compare simultaneous payload pointers, bytes offered for ownership, both route
outcomes, counters and packet provenance at all boundaries with journal on/off.
Exercise prolonged saturation without consumers, then drain and verify recovery
and ordering. Existing gate, runtime, automation and journal tests cover the
unchanged downstream behavior. This does not measure end-to-end tick latency.
Revert the ownership change together with its producer and fixture conversions;
no stored journal format or wire protocol changes.
