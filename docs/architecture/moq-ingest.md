# MoQ ingest (camera/mic publish over Media-over-QUIC)

Status: design note for the `moq-ingest` branch. R3: a new network input path. The output clock and engine isolation must hold against any publisher. The Android interop evidence (moq-android 0.5.3 / moq-ffi 0.4.27 against this engine's `H3Endpoint` + `MoqWt`) is in `examples/moq_interop.rs` and the branch report.

## Shape

A new `kind = "moq"` source is the MoQ peer of `kind = "webrtc"` (WHIP). An app publishes one broadcast whose path is the source id. The engine subscribes to at most one video and one audio rendition from it, decodes them off the clock, and publishes into the source's existing `TileStore` and `AudioStore`. Everything downstream (layouts, switcher, program bus, outputs) is unchanged and does not know the transport.

```
POST   /api/v1/sources/{id}/moq-publish   (Authorization: Bearer …)
   → 201 lease {lease_id, generation, url: https://host/moq/ingest/{id}?ticket=…,
                protocol, broadcast, tracks, expires_at}   (cache-control: no-store)
GET    /api/v1/sources/{id}/moq-publish/{lease_id}             → status (same Bearer)
DELETE /api/v1/sources/{id}/moq-publish/{lease_id}?generation=n → revoke
CONNECT /moq/ingest/{id}?ticket=…        (WebTransport on the front door's HTTP/3)
   → MoqWt::admit: claim single-use ticket (sync, before the 200)
   → accept: moq-net server, subscriber origin scoped to "{id}"
       catalog.json → pick ≤1 video + ≤1 audio rendition → subscribe
       frames → validate → IngestRing (bounded, drop-oldest, sync try_push)
drive_moq (ingest thread, std, per source)
   ← IngestRing.pop (non-blocking poll, 5 ms nap)
   → H264PacketDecoder → TileScaler → PtsNormalizer(Rtp32) → TileStore
   → OpusDecoder | AAC StreamAudioDecoder → RtpAudioRebaser → AudioStore
```

## Auth model

* The QUIC CONNECT never carries a long-lived credential. It carries only a server-minted ticket: 128-bit random, single use, 30 s to first use. It is stored as SHA-256, compared in constant time, and redacted (`ticket=<redacted>`) in every log line, error and `Debug`. A `?token=` query is refused (`401`) without touching the ticket store.
* The lease route authorizes the `Authorization: Bearer` header, in this order:
  1. `ces1.` prefix → the account-engine session (`PublishGrants::authorize_publish`, owned by account-engines). The result is final: never retried as a key or token.
  2. A control-plane API key: Write role plus `authorize_object(source_id)` (BOLA).
  3. The source's configured `token` (constant-time compare).
  With auth disabled (local mode), the request is a local admin.
* Granted tracks: a key or token grants camera and mic (the mic only when the source has `audio = true`). An account session grants exactly its `camera`/`mic`. Publishing an ungranted kind closes the session.
* Publisher identity is installation (session) / key id / `token`. A new ticket for the same identity replaces that identity's live session at once (its half-open leg is cancelled). A different identity gets `409` while a session is live.
* Revocation: the ticket claim calls `bind_session(grant_id, closer)` for account sessions. The closer is a sync, idempotent fence: an atomic flag plus a `watch` send, which the session task selects on. The session is also cut at `expires_at` by its own timer, and `DELETE …/moq-publish/{lease_id}` fires the same fence. Revoking ends the **live** session, not only future tickets.

## Bounds (invariants #1 and #10)

| Resource | Bound | Kind |
|---|---|---|
| Live ingest sessions | 1 per source; total shares `MAX_SESSIONS` (16) | policy |
| Unclaimed tickets | 4 per source, 64 total, 30 s TTL | policy |
| Handshake | 10 s (`EXTERNAL_HANDSHAKE_TIMEOUT`) | policy |
| Broadcasts per session | 1, path == source id (origin scoped) | policy |
| Renditions subscribed | ≤ 1 video + ≤ 1 audio | policy |
| Catalog | ≤ 64 KiB, first frame of `catalog.json` within 5 s | policy |
| Video AU | ≤ 2 MiB (frame size checked from the declared size before reading) | policy |
| Audio frame | ≤ 16 KiB | policy |
| Coded size / rate | ≤ 1920×1088, ≤ 60 fps (SPS-derived, checked after decode) | policy: software libav H.264 decode budget |
| Ingest ring | 64 video + 128 audio units, ≤ 8 MiB bytes; drop-oldest | real bound |
| moq-net cache | origin pool 8 MiB capacity, 2 s expiry | real bound |
| moq-net frame | 32 MiB (`MAX_CACHE_BYTES`) | real library limit, above policy |
| QUIC streams | 128 bidi / 128 uni per connection (`H3Limits`) | real bound |

2160p and >60 fps are refused by **policy**: nothing in the transport stops them, but a software H.264 decode of 2160p60 on a shared CPU is not proven to fit the budget. The output-side `VideoAdapter` window (4 MiB / 60 packets / 2 s) does not apply to ingest.

Every network-side hand-off is `try_push` into the ring: the moq-net reader never waits for the decoder, and the decoder never waits for the network. When the ring is full, the oldest unit is dropped and counted. After a video drop the decoder re-gates on the next keyframe, so a congested publisher costs picture freshness, never engine time. The ring is a `Mutex<VecDeque>` held for O(1) per push or pop, never across I/O. The output clock reads only the `TileStore`/`AudioStore` last-good, so an ingest stall shows as last-good, then `NO_SIGNAL` (the WHIP rules), never a missed tick.

## Timestamps

The hang legacy container carries the app's media clock in µs (64-bit, no wrap). Video runs through the shared `PtsNormalizer` (no wrap bits) on that µs clock; audio maps to the 48 kHz clock and runs through the **same** `RtpAudioRebaser` as WHIP. Jump and backwards handling are therefore shared and already tested. A jump over 5 s or a step backwards marks a discontinuity (re-anchor plus keyframe gate). Zero-length frames are skipped: moq-mux closes every group with an empty frame stamped at the next group's start.

## Orientation

The picture is shown upright with contain fit: black bars, never stretched or cropped. Apps send upright pixels (a portrait phone publishes e.g. 1080×1920 coded with no rotation). A catalog `video.rotation` in quarter turns (0/90/180/270) is honoured; any other value is refused as `unsupported_codec`. The size cap is orientation-agnostic: long side ≤ 1920, short side ≤ 1088. A mid-session coded size change refits from the next decoded picture, but it needs an IDR with SPS/PPS.

## Status and close codes

`GET …/moq-publish/{lease_id}` returns `state` (`waiting`/`connected`/`receiving`/`ended`), `receiving.{video,audio}` (decoded media in the last 2 s), `last_media_ms_ago`, `decoded_keyframe`, `dropped_units`, `end_reason` and, for `refused`, `refusal` (`wrong_namespace`, `ungranted_track`, `unsupported_codec`, `bad_catalog`, `frame_too_large`, `resolution_too_high`, `frame_rate_too_high`). Ended leases are kept for 60 s. The session is closed with application code 403 (revoked), 408 (expired), 409 (taken over) or 422 (refused). The HTTP/3 front door alone serves ingest; the standalone MoQ listener does not.

## Codec acceptance

* Video: `avc3.*` (Annex-B, parameter sets inline) or `avc1.*` (length-prefixed, avcC in the catalog `description`). Both feed `H264PacketDecoder`, which accepts Annex-B or AVCC. avc1 parameter sets from the catalog are prepended to the first keyframe.
* Audio: `opus` (48 kHz) or `mp4a.40.2` AAC-LC at 48 kHz, 1 or 2 channels (mono is upmixed to stereo). Other codecs or rates are refused at the catalog, not mid-stream.
* Container: `legacy` (or absent) only.

## Tests required before merge

Real QUIC on `[::1]`:
* e2e: moving pattern plus tone, with decoded pixels and tone energy checked in the source stores.
* Negatives: wrong namespace, `?token=` refused, bad or used ticket, ungranted track, second publisher (409) versus same-identity replacement, revoke mid-stream ends the session, oversized frame and catalog, stalled publisher with bounded ring memory and no engine wait, reconnect with a new ticket, ticket redaction in logs and `Debug`.
