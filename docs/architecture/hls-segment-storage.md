# HLS segment storage ownership (#777)

The range and reader bounds do not cover an initial GET that returns the
entire segment, a completed download waiting on publication, or the window
itself. Bound these independently on the network side. No engine clock,
output queue, playlist parsing, key handling or route changes.

1. Before dispatch reserve a segment lane and its full 64 MiB payload ceiling.
   Allow 32 process-wide and three per source statistics instance (including
   reconnect overlap). Denial leaves the request on the coordinator FIFO;
   retry on its next poll. Send the token with the successful result through
   decryption, channel and reorder storage until window handoff. A failed
   spawn, abandoned channel or failed transfer drops the token. A whole GET
   must not grow a vector past the ceiling to test for EOF.
2. Charge actual segment vector capacity to the retained window at publication.
   Eight entries of at most 64 MiB per fetcher and 1536 MiB process-wide.
   Reserve only the net increase over the entry being displaced. A full pool
   must still roll an equal-size window. On refusal leave the old window and
   local sequence intact, count a local pressure skip, and mark the next
   successful publication discontinuous. Never wait for an idle window to
   evict itself. Slow readers hold their own independent capacity leases.
3. Distinguish local pressure from network errors in counters and liveness
   diagnostics. Do not set the origin-bypass flag for local saturation.

Test maximum and over-limit streams, stalled publication, exact-capacity
replacement, refusal atomicity and release across repeated source teardown.
These are segment capacity ceilings, not process RSS: allocator transitions,
HTTP/TLS buffers, metadata, stack and OS buffers are additional. The caps
are per process, not across processes. Fair reusable execution and real host
measurements remain separate. Revert the change as a unit if required.
