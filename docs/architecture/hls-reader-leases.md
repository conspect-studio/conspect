# HLS reader leases and ordered handoff (#777)

Scope: coordinator and loopback I/O, not output clock or delivery. Two small
independent retention paths remain after range assembly admission:

* A hung head download can let later results accumulate in the reorder map.
  Count completed-but-unpublished results against the three download slots,
  including errors. Preserve the full three-segment startup and normal parallel
  transfer limit. A withheld slot must not be mistaken for origin loss. On
  playlist expiry, mark the actual sequence boundary, not the next completion:
  a dispatched older segment may still publish before the missing interval.
* The eight-entry window does not bound bytes pinned by slow readers. Before
  handing out a response Arc, charge its entire Vec capacity (even for a short
  range), conservatively per reader. Allow four maximum segments per fetcher
  (256 MiB, two rails plus overlap) and 1 GiB across the process. Zero-copy
  writes retain that charge through success, timeout, stop or disconnect. No
  permit waits: use the same closing HTTP 503 as connection pressure. Playlist
  requests need no payload lease; absent segments stay 404. Bound connection
  threads at 256 per process in addition to the existing 16 per listener.

Exercise stalled-head expiry and recovery, ordered gaps, repeated lease and
connection exhaustion/recovery, pinned evictions and healthy peer requests.
Rollback as a unit with no persistent migration. These are not aggregate
resident-set guarantees: the retained eight-entry windows and whole downloads
still need a separate budget and mixed-origin host measurements.
