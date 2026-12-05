# Cast: HEVC through a shared rendition bus — design note

Status: **slice 1 implemented** (HEVC bindings subscribable); slices 2–5 proposed. Class **R3**
(a runtime encoder lifecycle on the data plane). Tracks #699.

## Requirement

The operator's rule: the engine interrogates the receiver and sends the best codec the
receiver decodes **on the active transport** (HEVC before H.264), with no hard-coded
default and **no per-session encoder**. "We bus everything": a cast that wants HEVC
attaches to a shared HEVC rendition of the cast output's bus. If one is live it is reused;
otherwise one bounded rendition is acquired from the common encoder budget, shared by every
later receiver, and retired after a linger when unused. Composition and mixing happen
once; cast only muxes or packetizes.

## What exists

- **Production renditions.** Every output's video is one *key* in the
  `RenditionDispatcher`. Outputs with the same codec, geometry, bitrate and format share the
  key (`pipeline.rs` "one base encoder per distinct (codec, width, height, bitrate, fit)").
  Every binding is mirrored, without copies, into the `OutputWindowRegistry` that
  MoQ/WHEP/cast subscribers attach to.
- **HEVC renditions were invisible.** HEVC encoders open without global headers. The
  window tap dropped HEVC bindings outright, so even a production HEVC output (mda001's
  `srt-multiview`) could not be served over MoQ.
- **Live opens.** `OutputRouter` already opens encoders live, off the clock, with
  bounded admission (`DEFAULT_MAX_ENCODERS`), a forced first IDR, linger and a reaper.
  Its dynamic keys only re-point an existing output's video; they are never published as
  an `EffectiveBinding`.
- **Optional renditions.** The preview path (`preview_vertical.rs`, `optional_rendition.rs`)
  publishes extra bindings with their own `output_id` that copy the parent's audio. It
  starts only at tick 0 from a measured startup file, and only for H.264.

## Plan

1. **HEVC bindings are subscribable — done.** `HevcDecoderConfig` builds `hvcC` and the
   `hvc1.*` codec string from VPS/SPS/PPS (extradata or the first emitted IDR). It is
   byte-identical to FFmpeg's `hvcC` for a real libx265 emission. The tap publishes a
   pending HEVC binding at its first IDR, exactly as it does for H.264. MoQ reframes HEVC
   Annex-B to four-byte lengths. A MoQ adaptive ladder never mixes codec families.
2. **Reuse: cast attaches to a compatible production HEVC rendition of its bus.** The
   cast output gains a registry-only *codec alternative* binding: the video key of an
   existing production HEVC rendition plus the cast output's own audio tracks. It is
   assembled by the same dispatcher, has no physical sink, and is published as
   `<cast-id>@hevc`. Compatibility: same bus, `NoReorder`, strict HEVC RAP, geometry ≤ the
   cast output's format bound, same cadence. No new encoder.
3. **Acquire: a run-owned rendition broker** for buses with no compatible HEVC rendition.
   It extends the router's live-open path. A bounded request mailbox carries
   (bus, codec, geometry, bitrate); admission runs against the router's encoder budget
   after production reservations; the encoder opens off the clock with
   `start_at(tick)` and a forced IDR. Its dynamic key is published as a codec-alternative
   binding with the cast output's audio. A reference-counted demand lease holds it, and
   it retires after `LINGER_TICKS` with zero holders. One key per compatibility key,
   reused by every receiver.
4. **Ladder selection.** `cast_public::attach_moq` asks for the best family the receiver
   reported for that rung (`mse_video` for MoQ/HLS, `rtc_video` for WebRTC) that the
   engine can serve now: the HEVC alternative if published (or acquirable within a bounded
   deadline), else H.264. The rendition id comes from the engine's reuse/acquire result,
   never from the client. Audio labels and the cast gate are unchanged because the
   alternative carries the same audio components.
5. **HLS cast packager HEVC** (`hvc1` sample entry, `hvcC`, SPS-derived codec string,
   2-byte NAL headers, IRAP sync detection): its own PR. The HLS rung stays H.264 until it
   lands, and the ladder offers HEVC only on rungs that can carry it.

## Invariants

- **#1 (output clock).** Nothing new runs on the output clock. The alternative binding in
  step 2 is one more window assembly of packets already encoded. Step 3's open, encode and
  reap run on the router's existing off-clock threads; the bake consumer only does
  `try_send`.
- **#7 (encode once).** Step 2 adds no encoder. Step 3 adds at most one encoder per
  compatibility key, shared by every receiver. Audio is never re-encoded.
- **#10 (bounded).** The alternative binding uses the registry's bounded peer queues and
  has no physical sink. The broker's mailbox is `try_send` with a fixed capacity, and its
  encoder count is capped by the router budget. The control-plane wait for an acquire has
  a deadline and falls back to H.264.

## Tests

- Slice 1: hvcC/codec-string golden bytes vs FFmpeg; fail-closed CRA, duplicate-set and
  multi-layer cases; tap publication from a real libx265 IDR; HEVC Annex-B framing; ladder
  never mixes codec families.
- Slice 2: an alternative binding is assembled from the HEVC key with the cast output's
  audio (labels identical); a lost HEVC window gates only the alternative; an H.264-only
  receiver is unchanged.
- Slice 3 (chaos/soak): a hung open is quarantined; mailbox full → refusal, not a wait;
  attach/detach churn never exceeds one encoder per key; the last detach retires after
  linger.
