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
