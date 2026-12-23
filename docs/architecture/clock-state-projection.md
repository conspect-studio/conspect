# Engine state is built by its readers, not on the output clock (issue #769)

Status: design for the fix in issue #769. Class R3 (invariants #1 and #10).

## Problem

On every tick, repeats included, the output clock built a JSON document for the control plane:
tick, timestamp, canvas, one object per tile, the stream inventory of every input and the link state
of every push output. The control plane reads it only when a client connects or asks.

- **It could wait.** A `youtube` build took the lock of the resolve-error registry every tick. A
  thread descheduled while it held that lock could cost the clock its whole deadline.
- **It cost work every tick** that grew with inputs and tiles: cloned JSON trees, a sorted list, a
  string for every key.

## Decision

- **The clock publishes numbers and one shared map.** `EngineTick` holds the tick, its timestamp,
  the canvas size and an `Arc` of the source states. The map is copied only when a state or the set
  of sources changed; otherwise the clock publishes the same `Arc` again.
- **The reader builds the JSON.** The published value carries a projection function made once per
  run. `EngineStateSnapshot::to_json` calls it on the reader's thread. It reads the audio/video
  offsets, resolve errors, input inventories and push links at that moment.
- **The JSON is unchanged:** same keys, same order of tiles.

## What a reader sees

Tick, timestamp, canvas and tile states belong to one tick. The rest was never exactly of that tick
(push links were up to 15 ticks old); it is now current when read.

A reader that waits on a registry lock holds up only itself. It never holds a lock the clock takes.
Dropping an old snapshot on the clock drops an `Arc`, not a JSON tree, unless it was the last use of
an old state map.

## Not changed

Frames, captions, faults and audio still go to the output stage on every tick, repeats included.
They do not pass through this slot, which keeps only the newest value.

## Tests

- With the resolve-error registry locked by another thread, 100 ticks are published at once, and a
  reader gets its document after the lock is released.
- Publishing 100 ticks that nobody reads builds no document.
- An unchanged set of source states is published as the same `Arc`.
- The existing tests of the JSON, the realtime baseline and the REST reads.
