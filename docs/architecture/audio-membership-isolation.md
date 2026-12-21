# Audio membership handoff (#589, R3)

The live streaming clock emits bake work, not PCM. `apply_pending` precedes
`drive_audio_for_item` on the sole bake consumer. A late bake is still a real
cost even though it does not stall the producer clock. The channel writer is
**bake**, not the routing PUT; computing gains under a control read guard can
stall a membership write. The other direction is the hub holding its mailbox.
A preempted thread makes either hold unbounded regardless of measured averages.

* Take the membership mailbox with one try, defer on contention (no spin,
  no eviction), recover poison as before. Keep the admission ceiling, latest
  state lookup, 16-change drain, capacity wakeup and close protocol. Other
  work, including gains and repoints, must still run. A continuously held
  producer can delay membership, never the rest of bake. No fairness promise.
* Publish immutable channel maps through the existing swap cell. Only bake
  changes points; copy at most once per nonempty drain and publish one batch.
  Keep old snapshots valid for readers. After publishing, recheck joining gains
  before PCM. A PUT publishes routing before sampling channels. Paired sequentially
  consistent fences between publication and read prevent both parties seeing
  the other's old snapshot (store buffering). Either PUT covers the join or
  bake sees the new routing. Never keep an outgoing channel in the new map.
* Exercise stalled control snapshots, a wedged mailbox, live gains and terminal
  leaves. Assert progress while the lock is still held, not a permissive latency
  threshold. Preserve existing overflow, shutdown, race and alias regressions.
  No change to routing policy, repoint admission (#588), API or clock.

## Baseline measurement

On Linux, unoptimized native FFmpeg unit build of `4a2f4718b`, temporary
`Instant` probes directly after acquisition and before unlock measured 100
rounds of joining then removing 256 IDs on the same bus. Drain 16 per call,
no capacity waits. Maxima over 51,200 producer inserts and channel writes
and 3,200 bake drains, versus a 40 ms (25 Hz) tick:

| Critical section | Maximum | Tick share |
| --- | ---: | ---: |
| Hub mailbox | 71.854 µs | 0.180% |
| Bake mailbox | 107.142 µs | 0.268% |
| Bake channel write | 47.394 µs | 0.118% |

This is churn, not a bound on scheduling or acquisition latency. In a separate
forced preemption test, holding the mailbox prevented completion through the
five-second watchdog before the change. With the nonwaiting drain, 10,000
iterations complete while the producer still holds it. Membership resumes on
release. A retained channel snapshot likewise permits an entire replacement
batch. The mailbox now holds IDs alone, so draining cannot release a stale
store under the mutex.
