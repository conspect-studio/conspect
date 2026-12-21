# WHEP preview time and isolation (#771, R3)

Preview is not Program. Never change the engine cadence, sample count or output
PTS to service a viewer. Both standalone and unified transports must run their
socket, ICE, TURN and DTLS work independently of codec work. Move standalone
encoding to the same dedicated pump implementation used by unified preview.
Use one pump per provider, no extra worker per viewer and no queued encode jobs.

Give each viewer a monotonic epoch on first pump (including a missing image).
At elapsed `t` nanoseconds the newest due slot is `floor(t * 15 / 10^9)`.
Attempt at most that slot, only once, and stamp `slot * 6000 mod 2^32` in the
90 kHz video domain. Consume a missed/failed slot too. A static image can be
repeated at 15 Hz, not once per socket wake. Resume at the current slot after
a stall, never encode a backlog. Derive the next absolute deadline with ceiling
division. Wake at least every 20 ms for audio under normal load, without adding
codec duration to every period. PCM remains sample-timed at 48 kHz. No new
synchronization between preview viewers and the output clock.

Snapshot media references under the registry mutex, not demand guards. Do not
hold it across codec work, audio fanout, checking transport liveness or dropping
leases. A concurrent close may leave one bounded media pass with a disconnected
feed, not a retained source lease. Keep existing shallow drop-oldest rings; cap
one pass at the depth observed before draining. End pump on provider teardown.
A wedged codec can delay the shared media pump, but must not block registry
join/close or transport timers. Per-viewer codec isolation and correcting any
PCM time lost to prior tap eviction are separate from video scheduling.

Exercise exact boundaries, missing images, 1/20/100 ms wakes, late resumes,
timestamp rollover, retained static frames and a stalled codec. Measure encoder
work separately from network delivery: feed timestamps are not wire capture.
