# VT transport telemetry

## Status

Proposed implementation note for the authorized VT deck status endpoint.

## Design

The ingest thread owns `MediaPlayer`, its source-frame cursor, and applied transport state. The control plane must not read those local values through a lock or a message exchange that can delay output. Publish a compact status snapshot only from the ingest thread, after it applies mailbox verbs and after it advances the actual source frame. Readers use an atomic snapshot and never write to or wait on the ingest thread.

Use fixed-size atomic fields for frame position, transport discriminant, armed-exit bit, and active generation. Do not allocate per frame. The active generation is published with release ordering after the fields; readers acquire it and validate it before and after sampling. Ignore stale updates from a prior generation. On clip adoption, publish the new committed generation and reset the position only at the actual adoption boundary. A seek updates position only when the decoder reaches and publishes its target; a rejected seek must retain the last actual published position and expose its fault.

The request handler first checks read role, authorizes the exact player ID, and confirms that the configured player exists. The runtime provider then reads the current committed binding and bounded snapshots. It returns only the active source identity and native facts for that player. It does not return artifact owner, capture job, filesystem path, URL, or another player's data. Before a media commit, media fields are null; transport and position still reflect the actual player state.

The status endpoint samples state on request. It does not create an event, alter the output clock, or block the output thread. The output tick and existing `stream_player` loop remain the sole data-plane authorities.

## Held seek and jog (R3)

A paused or cued seek must display the selected frame without starting playback. Arm the existing bounded seek preroll on the ingest worker only. While held, consume packets only for that pending target. Once admitted, publish a single picture at the ordinary heartbeat stamp, then hold it. Never toggle playback or start audio for a jog. A failed seek, exhausted preroll or missing target retains the last picture and clears the one-shot request. The clock never waits for this work. Use the existing seek barrier to prove uninterrupted clock output and the GOP fixture to check exact held images. Revert the held-seek branch if the barrier, held-frame or sequential-playback tests fail.

## Origin-paced ingest (#811, R3)

The first deployed observation measured a 102-frame 30000/1001 clip at 22.19 frames/s while the output held its cadence. The ingest worker slept one full period **after** decode, conversion and publication. The extra work therefore accumulated as slow motion. For a committed clip, sample the same origin again after work. Sleep only the positive remainder to the next stamp's release boundary, at most one period. Use this calculation at the early gate too. Preserve a full-period wait on an unchanged clock, and the existing low-rate N/A and error backoffs. Late work accrues no catch-up debt: the next iteration still jumps the stamp cursor to the current boundary, never skips decoder frames or bypasses the release gate. No output executor, PTS calculation, audio rail, queue or lock changes. Test an injected fractional origin with 12 ms work, a stalled clock, and overruns. Re-run the blocked-worker output proof and measure wall-clock advancement on the deployed VT. Roll back to the prior binary and UI if output misses or release-ahead violations increase.

## Acceptance / chaos coverage

Add deterministic tests for generation races and status sampling while the player worker is deliberately stalled in a seek/open path. Assert that the output-clock test continues to emit correctly stamped ticks, stale-generation telemetry cannot overwrite a newer commit, and a failed seek leaves the last actual position intact. Route tests must reject unauthorized IDs and must not expose active source identity to an out-of-scope principal.

## Risks

A writer that publishes requested rather than applied state would report false status. Update position only from source-frame facts at the successful publication boundary. Do not derive source frame from wall time, output time, or an interpolated floating cadence. A lock, channel send, heap allocation, or await on the ingest/output path is prohibited.
