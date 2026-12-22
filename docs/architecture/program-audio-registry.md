# Program audio registry (#150, R3)

A `ProgramEncoder` represents one program mix, not an output, source or
viewer. Resolve requests at construction, before ticks. Open one audio state
(codec, FIFO and sample cursor) per distinct `AudioEncodeConfig`: exact libav
name, sample rate, channel count and bit rate including zero. Preserve first
request order and keep the configured program stream first. Reject additional
renditions without a primary. If any open fails, drop the whole new producer.
No global cache, hot additions, per-packet key construction or registry lock.

The existing primary methods, stream metadata and discrete tracks retain their
meaning. Tracks are different content even with identical settings, and must
never alias this registry. For each distinct additional key, the producer feeds
one block in that key’s own PCM shape and at its own rate, not once per sink.
No implicit resampling or remix. Timestamp from accumulated samples only;
video tick and other audio clocks are independent. The consumer associates each
packet batch with the same key used to obtain its stream parameters. Keep drain
batches separate too: a flat legacy finish must reject multiple renditions
before consuming anything rather than leak another stream into the primary.

This is a producer API, not a new configuration or scheduling path. No new
encodes on the engine clock. Future per-output selection (#151) must group sinks
before feeding, route only their selected stream, and retain bounded isolation.
The separate worker pipeline and WebRTC Opus path (#153) are not switched here.

Verify actual opens with a thread-local test probe, duplicate-heavy requests,
uneven interleaving and independent FIFO tails, unknown keys, partial startup
failure, single-stream compatibility and idempotent drain. No client I/O or
queue is introduced into the producer.
