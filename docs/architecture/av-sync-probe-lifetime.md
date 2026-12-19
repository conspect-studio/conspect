# Live A/V offset probe lifetime (#774)

The meter observes the program mix on the bake consumer, never the engine
clock. A strip count is not membership: replacing A with B, reclassifying a
store, or starting a new producer for A can leave that count unchanged.

* Read borrowed timeline route IDs after the bus applies its pending changes in
  both consumer variants. Do not allocate an ID list or change mixer routing,
  output position, fade retirement or the tick's budget. Use the actual route
  set, not a count or a hash that can alias another membership.
* Acquire the probe only while the source lifecycle lock proves the producer
  owns the current token. Retire the registration under that same lock on
  every advance (including removal, replacement and owning-run teardown).
  Producers keep their own log handles. Late writes go only to detached logs.
* Publish registry snapshots from lifecycle/connection paths. Never acquire a
  registry or lifecycle mutex on the bake path. Probe allocation stays lazy;
  a source with no measurement producers needs no logs. Readers can retain
  one previous snapshot while sampling. The lock order is lifecycle then
  registry writer, never the reverse.
* Track probe identity as the measurement generation. Replace the window on
  any identity change, evict absent routes every sample, and clear missing
  offsets. A status call captures current membership and returns an owned map
  of scalar medians. Never republish a retired probe into the registry. Emit
  the missing-evidence message only on entry, not every five seconds.

Verify equal-count replacements, changed store class, same-ID late writers,
missing evidence and 10,000 unique memberships. Retain existing offset sign
and cadence tests. Roll back these telemetry changes together; there is no
persistent state or protocol migration.
