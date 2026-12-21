# Focus preview video sharing (#228)

One provider-local video rendition per exact WHEP scope (including entity ID),
negotiated codec and, for the wall, layout generation. Program and named
outputs stay separate even when reading the same canvas. Unknown scopes fail
closed. No user-supplied string concatenation or process-wide cache.

The existing short driver lock serializes lookup and weak registration only.
Prune expired weak references on lookup. A negotiating or active viewer owns a
strong reference. A pump snapshot may finish one in-flight pass after release;
it owns neither the demand lease nor the provider. Failed offers, explicit
release and silence reaping drop ownership normally. The final reference
releases the codec; no idle timer, worker per viewer or retained GOP.

## Clock and isolation (#1, #10)

Keep the single off-clock pump and elapsed-slot scheduler. Group the live
snapshot by rendition identity before sampling. Poll each video clock and
encode at most once per pass regardless of viewer count or codec latency.
Fan immutable access-unit bytes to **separate** depth-three drop-oldest rings.
No encoder, fan-out or transport work under the registry lock. A codec stall
can still delay other previews on the pump, never the engine or socket timers.
Keep audio negotiation, audio feeds, focus limits, leases and authorization
per session. No change to the output program or to post-mix Opus ownership.

The existing egress keyframe gate is per receiver. New peers skip deltas until
the next natural IDR (nominal GOP two seconds). PLI/FIR re-arms that receiver
only; it does not reopen or force the shared encoder. RTP timestamps follow
the common video clock, not the age of individual connections. Test real
H.264 late join, slow consumer overflow, pointer identity, continued delivery
after the first owner leaves, key separation and final reclamation.
