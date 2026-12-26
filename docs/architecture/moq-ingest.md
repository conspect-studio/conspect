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

* The QUIC CONNECT never carries a long-lived credential. It carries only a server-minted ticket: 128-bit random, single use, 30 s to first use. It is stored only as its SHA-256 digest and looked up by that digest in a hash map (SipHash over the digest: the lookup's timing depends on the digest, never on the ticket text, so no prefix of a valid ticket can be learnt), and redacted (`ticket=<redacted>`) in every log line, error and `Debug`. A `?token=` query is refused (`401`) without touching the ticket store.
* The lease route authorizes the `Authorization: Bearer` header, in this order:
  1. `ces1.` prefix → the account-engine session (`PublishGrants::authorize_publish`, owned by account-engines). The result is final: never retried as a key or token.
  2. A control-plane API key: Write role plus `authorize_object(source_id)` (BOLA).
  3. The source's configured `token`. The hub holds each source's live definition (policy and token SHA-256 digest, swapped together in one step on every applied config change; constant-time digest compare; the text is never stored, logged or rendered). A changed token works at once; the previous one is refused for new leases with `moq-token-changed` (403: a person must give the publisher the new token; retrying will not help), while a session already running stays up. A removed token is refused the same way while API keys and account grants keep working. A refused update leaves the old definition in force.
  With auth disabled (local mode), the request is a local admin.
* Granted tracks: a key or token grants camera and mic (the mic only when the source has `audio = true`). An account session grants exactly its `camera`/`mic`. Publishing an ungranted kind closes the session.
* Publisher identity is installation (session) / key id / `token`. A new ticket for the same identity replaces that identity's live session at once (its half-open leg is cancelled). The replaced session ends `superseded` with no person-code. A different identity gets `409` while a session is live or reserved.
  * Supersede happens at the new ticket's **claim** (`IngestHub::claim`, `crates/multiview-moq/src/ingest.rs`: the `replaced` block fires `EndReason::Superseded` on the old fence), before the new leg has announced or carried media. There is one live lease per source (`state.live`); the new leg inherits the old one's session slot and gets a fresh ring, and the old leg's ring is closed, so none of its late groups are read. A parallel "hedged" second leg therefore ends the first at once: break-before-make.
  * Option, not built (decision 2026-12-25: measure phone outages first; the app keeps its leg through a short stall and switches at 5 s): **make-before-break**. Defer the supersede from claim to the new leg's first accepted media unit, keeping both legs admitted meanwhile (two slots, bounded by a short deadline), and feed the programme from the old ring until the switch. Cost: a second slot and ring per source during the overlap, and the claim path's single-`live` invariant becomes two-phase.
* Account sessions are the engine's own store (`AccountGrants`, the same one WHIP, WHEP and source tally use; it implements `PublishGrants`). The claim binds a `MoQ` leg: `bind_leg(session, lease_id, probe, closer)`. The probe asks the hub whether the lease is still live, so a leg that ended on its own (network loss) is dropped once by the account sweep without firing, and the redial grace starts. The publisher's `DELETE` of its lease drops exactly that leg (`leg_gone`, keyed by the caller's own session). A leg of the other transport (WHIP) replacing it closes it silently (`superseded`). The account's end reason maps to the session end and its close code: member removed 423, engine unlinked 424, operator ended 410, taken over 409, the user's own stop silently, anything else 403 `revoked`. A later lease with that session token is `410` with the exact slug (`member-removed`, `engine-unlinked`, `user-stopped`, …), as WHIP answers it.
* Revocation: the ticket claim binds the leg for account sessions (above). The closer is a sync, idempotent fence: an atomic flag plus a `watch` send, which the session task selects on. `DELETE …/moq-publish/{lease_id}` fires the same fence. Revoking ends the **live** session, not only future tickets.

## Nothing stops a broadcast but an explicit stop (owner decision)

* Grant or engine-session **expiry never closes a live publish**: `expires_at` only bounds minting. A minted ticket stays good for its 30 s TTL. Only the publisher's own `DELETE`, an operator end (`IngestHub::end_source`) or a revoke closes the session.
* **Loss keeps the source.** Transport loss, an idle timeout, a network change or an engine restart ends the session as `closed`/`shutdown` but leaves the source **reserved** for the same publisher identity for `RESERVATION_GRACE` (15 min, policy). The publisher may redial at any time in that window: a new lease and ticket, with no operator action. Another identity gets `409` until the grace passes or the reservation is cleared by an explicit stop. Meanwhile the tile shows last-good, then `NO_SIGNAL` (the WHIP rules). The status of the ended lease reports `reserved_ms`.
* Reservations persist to `<state_dir>/moq-ingest-reservations.json` and are restored at start-up. The file holds no identity: only an HMAC-SHA-256 of it under a per-engine secret kept beside it (`moq-ingest-reservations.key`); both are written `0600` through a uniquely named temp file, `fsync`ed, then renamed. A restored reservation is never a credential: it grants no ticket and no session, it only refuses other identities until a lease with a valid credential arrives. While running, deadlines are monotonic (a wall-clock step does not stretch or cut them); on restore a deadline is clamped to the grace. A source that was live when the engine died is reserved for a fresh grace from the restart. Revoking the grant of a session that already ended (member removed, engine unlinked, revoked) drops its reservation.
* **Runtime limits degrade; they do not close.** Each one drops, resyncs at the next keyframe and reports `degraded` in the status for 5 s:

| Condition | Action | Reported |
|---|---|---|
| AU over the frame cap | skipped unread, rest of its group dropped, ring gap → keyframe gate | `frame_too_large` |
| Ring overflow (decoder behind) | drop-oldest, gap → keyframe gate | `overflow` |
| Timestamp jump > 5 s or backwards | re-anchor (discontinuity) | `timestamp_jump` |
| Decode error | decoder reset, keyframe gate | `decode_error` |
| Decoded picture over the size cap | not shown, decoder reset, keyframe gate (an encoder restart within the cap recovers) | `resolution_too_high` |
| Rate over the cap | pictures thinned to the cap (decoded, not shown) | `frame_rate_too_high` |
| Arrivals over 4× the cap for 3 windows | keyframes only reach the decoder until a window is under the line | `frame_rate_too_high` |

* **Where the refusal line is.** Only what cannot become valid is refused, and closes the session with `422`: configuration errors that no retry fixes (wrong namespace, ungranted track, unsupported codec or container, bad or oversized catalog, a catalog that **declares** more than the cap). A catalog update is policy-checked like the first catalog, so an update cannot smuggle in an ungranted track. **Runtime media never closes a session**, floods included: oversized frames are skipped unread however many arrive (the warning is logged once per 10 s window past 120), and an arrival rate over 4× the cap for 3 consecutive 2 s windows sheds the decoder to keyframes only (each decoded alone, bounded cost) until a window is back under the line. Both report their `degraded` code so the app lowers its settings.
* **Renditions follow catalog updates.** The reader keeps `catalog.json` subscribed. An update may drop video (heat, battery, the camera taken by another app) while audio continues, bring video back later in the same session, or change the coded size after an encoder restart. The decoder reopens the changed path and gates video on a keyframe with in-band SPS/PPS.

## Bounds (invariants #1 and #10)

| Resource | Bound | Kind |
|---|---|---|
| Live ingest sessions | 1 per source; total shares `MAX_SESSIONS` (16) | policy |
| Redial reservation | 1 identity per source, 15 min grace after loss | policy |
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

## Lead (how far behind real time a phone is played)

A phone's sound and picture are played `lead_ms` behind its own timestamps: 250 ms by default; 40 to 1000 ms may be set per source. The lead is the cushion that rides out a network stall. The operator sees it in ms with its reason ("rides out a 250 ms dropout") and can lower it on a good link. Changing it is a policy edit: the running session follows it live, with no reconnect.

**What the lead buys** (`crates/multiview-audio/tests/live_cushion.rs`: 20 ms frames, the backlog delivered in one burst after the stall, bus read per 40 ms tick):

| Stall | Lead 100 ms | Lead 250 ms | Lead 500 ms |
|---|---|---|---|
| 100 ms | none | none | none |
| 250 ms | 137 ms dropout | none | none |
| 500 ms | 377 ms | 227 ms | none |
| 1000 ms | 857 ms | 707 ms | 457 ms |

The rule is dropout ≈ stall − cushion, heard as one clean hole with 2.5 ms fades. The cushion is the lead plus up to about 100 ms of read and block granularity. Its exact value per phase is held by `live_cushion::a_stall_costs_exactly_what_its_phases_predict`; the operator's estimate, the stall minus `audio_buffered_ms`, is within 43 ms of what is heard. The lease status reports `audio_buffered_ms`, the cushion the placer holds, smoothed over 4 s. It lags a change by seconds (joining, a stall, a lead change), so read it in steady state. Nothing repeats or reorders. After the stall, sound is back on the session's anchor within 12.5 ms, so it stays with its pictures. Audio that arrives behind the bus is discarded and counted; it is never played late and never written over audio already placed.

**Where the lead sits in the total delay.** The lead is measured from the sender's timestamp. It *contains* the reorder wait: a group that is waited for (lead + 100 ms `REORDER_MARGIN`) and still arrives inside the lead costs nothing. A group later than the lead is already behind the bus, and its audio is discarded as late. The 30 ms start hold happens once, before the first unit, and is then absorbed: the session's anchor is the bus cursor plus the lead *at the first placed block*, so the hold delays when the source first appears, not its steady-state delay. Steady state, from a sample's capture on the phone to the programme output:

`phone encode + uplink one-way + lead + bus read (≤ 1 tick, 40 ms at 25 fps) + programme encode/packaging`

The lead is the only term the operator sets. On a 40 ms uplink with the default 250 ms lead this is about 300 ms plus the output encoder's own delay.

**Two-way conversation.** A presenter on a phone hears the programme return without themselves (a mix-minus), so the lead adds no echo. It does add to the conversation round trip: phone → programme is the delay above, and programme → phone is the return path's own delay (for example a WebRTC return, ~150–300 ms). That makes a round trip of about 0.6 s at the default. On a known-good link (wired or Wi-Fi with no stalls in the counters), lower the lead to 100 ms or below.

**Changing the lead live.** Sound and pictures move by the difference at once, together (the placer's timeline and the picture delay line). A rate change is not used: 500 ppm would take minutes to move 100 ms. What is heard:

- **Raise:** one marked gap of the difference (a fade-out, silence, then a fade-in), with nothing lost and nothing repeated. Pictures hold the last frame for that time.
- **Lower:** the difference of not-yet-heard audio is skipped at one faded splice. Nothing repeats. Waiting pictures that would now show after the next picture are dropped with that audio, so pictures never repeat or reorder either.

Tested both ways under tone (`a_live_lead_change_never_repeats_and_moves_sound_with_pictures`).

**Pictures ride the sound's mapping** (`live_av::PictureClock`). The placer's mapping from sender time to bus frame (`LiveAudioClock::position_of`: anchor, lead, gaps, start cut, re-anchors and the drift stretch) also places every picture: the phone's audio store is a timeline store, so a bus frame is an output-timeline frame, and a picture with sender time *t* is stamped at the output time where the sound of *t* plays, minus half an output frame. The tile selects the latest picture at or before each tick, so the picture shows on the tick nearest its sound, whatever its arrival jitter. The lead is held as compressed access units (at most 120 units and 8 MiB per source): each is decoded, in decode order, 60 ms before its hand-over, so the decoded line holds a few pictures whatever the lead (capped at 12; 1080p NV12 37 MB, 2160p 149 MB per source). A full decoded line drops its oldest picture, counts it and marks the session degraded (`overflow`). Pictures are handed to the tile two output ticks before their tick (at once if that has passed: a slow decoder never queues a picture behind its own tick). Because one mapping places both, a re-anchor, a lead change or the servo moves sound and picture in the same tick range. Nothing here locks: `position_of` is plain arithmetic on the decode thread's own state.

A/V that placement leaves (sound minus picture, sender A/V in step), steady state:

| Source → output | Bound | Notes |
|---|---|---|
| 25 → 25, 50 → 50, 30 → 30 fps | within ±half an output frame (±20, ±10, ±16.7 ms), constant per session | the phase of the sender's frames against the ticks; the default bus read and placement are sample-exact |
| 25 → 50 fps | ±10 ms | every source picture covers two ticks; the nearest is chosen |
| 30 → 25 fps | ±20 ms per picture | one picture in six never reaches a tick (the output cannot show it); the offset walks through −20…+20 ms over each 200 ms cycle |

A source with no sound (camera only, mic refused, or sound not yet arrived or away for over 2 s) has its own anchor with the same lead: the first picture at output now + lead, later ones by sender time, re-anchored when a picture would be over a lead late or four leads early. A hand-over between the two continues from the last placement, so it moves the pictures once, by the difference of the two anchors (bus read-ahead + one tick, plus the sender's own A/V skew; tens of ms in practice): forward, one picture is held longer; back, the waiting pictures it overtakes are dropped. Nothing is shown twice or out of order. Before the programme's clock starts, pictures wait the lead by wall time (they cannot be selected then anyway).

**WHIP** pictures are placed the same way, with one extra step: the publisher's video (90 kHz) and audio (48 kHz) RTP clocks share no reference, because RTCP sender reports are not read yet. `live_av::SenderMap` maps video sender time onto audio sender time from arrival, using each packet's network receive instant (a video access unit is timed at its last packet). It takes each medium's minimum transit over a 2 s window, and the offset is the difference of the two minima. While either medium is under 500 ms old the offset follows the minimum so far. After that it slews at most 1000 ppm, so 100 ppm crystal drift is tracked and no picture repeats or skips for it. It steps only on a restart: a new audio leg, or a transit jump of 1 s or more (an SSRC or timestamp restart). The session's first picture is handed over at its own tick, because an empty tile draws its earliest picture even when stamped ahead. Measured (`whip_program_output`, 25 fps): picture and sound within one output tick (0 to +40 ms), at engine start and for a publisher joining 3 s late; the fixture's own onset is 0 ms. **Limit:** this measures arrival, not capture. A constant difference between the sender's own audio and video paths (capture, encode, pacing) is invisible here. RTCP sender reports (NTP ↔ RTP per SSRC, exposed by str0m on every packet) would measure it, and are the right long-term source.

**Re-anchors** (counted per session):

- Audio returning after more than 2 s without audio.
- A new session leg.
- A lead above 4× the target, which is drained first and never overwritten.
- A lead held under 20 ms for 200 ms while arriving at real time: the path's delay grew for good.

A stall's burst never re-anchors. Clock drift between the phone and the engine is servoed by an inaudible stretch (±500 ppm).

**Adapting the lead to measured jitter** is a later step. The status counters (late-discarded audio, re-anchors, longest gap) record what real phones see, so it can be judged from data.

## Orientation

The picture is shown upright with contain fit: black bars, never stretched or cropped. Apps send upright pixels (a portrait phone publishes e.g. 1080×1920 coded with no rotation). A catalog `video.rotation` in quarter turns (0/90/180/270) is honoured; any other value is refused as `unsupported_codec`. The size cap is orientation-agnostic: long side ≤ 1920, short side ≤ 1088. A mid-session coded size change refits from the next decoded picture, but it needs an IDR with SPS/PPS.

## Status and close codes

`GET …/moq-publish/{lease_id}` returns `state` (`waiting`/`connected`/`receiving`/`ended`), `receiving.{video,audio}` (decoded media in the last 2 s), `last_media_ms_ago`, `decoded_keyframe`, `dropped_units`, `degraded` (above, while live), `end_reason`, `reserved_ms` (after a loss) and, for `refused`, `refusal` (`wrong_namespace`, `ungranted_track`, `unsupported_codec`, `bad_catalog`, `resolution_too_high` (declared), `frame_rate_too_high` (declared); `frame_too_large` is no longer sent and stays reserved). Ended leases are kept for 60 s.

| `end_reason` | Close code | Waits for a person | Frees the source |
|---|---|---|---|
| `superseded` (same publisher's newer lease) | none (plain cancel) | no | no (new session holds it) |
| `stopped` (own `DELETE`) | none | no | yes |
| `closed` (transport loss, idle) / `shutdown` | none | no | no: reserved 15 min |
| `source_removed` (the source left the config) | 404 | yes | yes |
| `revoked` (deliberate revoke) | 403 | no | yes |
| `refused` | 422 | no (fix the stream) | yes |
| `taken_over` (another installation) | 409 | yes | n/a |
| `operator_ended` (`IngestHub::end_source`) | 410 | yes | yes |
| `member_removed` (account) | 423 | yes | yes |
| `engine_unlinked` (account) | 424 | yes | yes |

408 is reserved and never sent: expiry no longer closes a session. `taken_over` is not produced today (another identity is refused at lease time). Lease-route refusals are `application/problem+json` with `type: /problems/<slug>`: `forbidden`, `unauthorized`, `moq-token-changed` (403/401), an ended account session's slug (410), `not-found`, `moq-publisher-conflict` (409), `moq-capacity` (429), `moq-unavailable`/`account-unavailable` (503). 409, 429 and 503 carry `Retry-After` (delta-seconds: the reservation left or 30 s while live; the oldest pending ticket; 30 s or 5 s). The HTTP/3 front door alone serves ingest; the standalone MoQ listener does not.

## Codec acceptance

* Video: `avc3.*` (Annex-B, parameter sets inline) or `avc1.*` (length-prefixed, avcC in the catalog `description`). Both feed `H264PacketDecoder`, which accepts Annex-B or AVCC. avc1 parameter sets from the catalog are prepended to the first keyframe.
* Audio: `opus` (48 kHz) or `mp4a.40.2` AAC-LC at 48 kHz, 1 or 2 channels (mono is upmixed to stereo). Other codecs or rates are refused at the catalog, not mid-stream.
* Container: `legacy` (or absent) only.

## Tests required before merge

Real QUIC on `[::1]` (`crates/multiview-control/tests/moq_ingest.rs`), plus the decode loop with ffmpeg-made H.264/AAC (`crates/multiview-cli/src/moq_ingest.rs` tests):
* e2e: moving pattern plus tone, with decoded pixels and tone energy checked in the source stores.
* Negatives: wrong namespace, `?token=` refused, bad or used ticket, ungranted track, second publisher (409) versus same-identity replacement, revoke mid-stream ends the session, oversized frame and catalog, stalled publisher with bounded ring memory and no engine wait, reconnect with a new ticket, ticket redaction in logs and `Debug`.
* Owner semantics: credential expiry does not cut or refuse; loss keeps the source reserved and the same publisher redials (another gets 409); reservations survive a restart; an oversized frame degrades and the session continues from the next keyframe; an over-cap picture degrades and an encoder restart within the cap recovers; audio continues while video is away and video returns at a new coded size.

## Catalog `flip`

`video.flip` is accepted and **ignored**: the engine never mirrors. A phone's front camera sends un-mirrored pixels, and `flip` describes the phone's own selfie preview. Mirroring would show text and gestures backwards on the programme, and refusing would break any app that sets the field for its preview. Rotation (`video.rotation`, quarter turns) is applied.

## Live sources

`moq` sources are live config objects. The ingest hub and its routes exist on every engine built with `moq-output`, also one that booted with no `moq` source.
* **Add**: the hub learns the source (policy and token) when the config change applies, before anything routes it. A phone can lease and publish at once: status `connected`, not yet decoding.
* **Route / unroute / layout change**: these start or stop the decode rail only. They never end the session. A stopped rail hands the live session back to the hub, and the next start picks it up without a redial.
* **Edit**: policy and token swap together; a running session stays up (see the token rules above). A media edit to another kind removes the `moq` definition.
* **Remove**: the session ends `source_removed` (close 404, frees the source, waits for a person); its tickets burn and its reservation goes.
