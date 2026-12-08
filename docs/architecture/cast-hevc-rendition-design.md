# Cast: HEVC through a shared rendition bus — design note

Status: **slices 1–2 implemented** (HEVC bindings subscribable; Program-only reuse). Slice 2 is
superseded by the **follower** model below (slices F1–F4), because it is not bus-aware: a cast
output routed to a layout was served Program's HEVC picture. Class **R3**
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
2. **Program-only reuse — done, superseded.** `<cast-id>@hevc` reads an existing production
   HEVC key of the same geometry. It is correct only while the cast output is on Program.

### The follower model (replaces slices 2–5)

"We bus everything": the cast output's picture is a bus (`program`, `aux:<layout>`,
`src:<id>`, ...). A cast that wants HEVC reads **an HEVC rendition of that same bus**. The
engine keeps one such rendition per (bus, format, HEVC settings), shared by every receiver
and every output, budgeted and lingering like every other routed key.

- **F1 — follower outputs.** For each cast output `C` whose run has an HEVC rendition setting
  of the same geometry, cadence and format, the run adds a registry-only *follower* output
  `C@hevc`: a router output whose settings are that HEVC rendition, whose base key is the
  HEVC Program key, and whose feed format is `C`'s. It has no physical sink.
- **F2 — audio is the parent's, byte for byte.** The dispatcher composes a follower's
  program-audio slot from its parent binding's composed audio of the same window (shared
  packet refs; no second AAC encode, no second private audio bus). A follower window whose
  parent window was not composed (parent held, gap, loss) is not offered; the follower
  reports a loss and resumes at its next RAP.
- **F3 — the follower tracks the parent's bus.** When a take for `C` is processed, the
  router starts the follower's own take to the same bus at `C`'s settings-independent feed
  (shared open via the normal path: `(bus, format, settings)` reuse, admission against
  `max_encoders`, charged to the internal principal `cast-hevc`, linger). The parent's take
  is **never** delayed or refused because of its follower. When both are warm before the
  parent's move, they cut at the same tick. Otherwise the follower is **withheld** from the
  parent's cut tick until it lands on the parent's bus at a RAP: withheld windows are not
  offered (a loss, so subscribers resume only at a RAP). The follower is therefore never
  offered a picture that differs from the parent's at the same tick, which keeps the cast
  identity gate's labels (judged against the parent's change list) truthful.
- **F4 — fallback is H.264 of the same bus.** A follower that cannot align (admission refused,
  open/warm deadline, encoder failure, fallback) stays withheld and is reported
  *unaligned*. Its subscribers are ended (registry terminal), the receiver re-attaches on the
  same rung, and `cast_rendition` offers only an aligned follower, so the receiver gets the
  parent's H.264, which is always the right bus. The receiver re-creates its MediaSource
  when a lease's video codec changes. The follower retries alignment on the next parent take
  or after `ALIGN_RETRY_TICKS`.
- **F5 — HLS cast HEVC**, in two parts. *Packaging (done):* `CastPackager` and its validator
  carry HEVC (`CastVideoCodec::Hevc`: `hvc1`/`hvcC` init, `hvc1.*` `CODECS`, length-prefixed
  samples, IDR-only segment starts, a new init behind a discontinuity). *Delivery (open):* a
  packager sink for the follower, its stream URL, the ladder's offer and the receiver's HLS
  acceptance check. Until it lands the HLS rung stays H.264.

Ladder selection is unchanged: `attach_moq` passes the receiver's MSE families; the engine
offers the first family it serves **aligned** now.

## Invariants

- **#1 (output clock).** Nothing new runs on the output clock. Followers live on the bake
  consumer (router + dispatcher), like every routed output. Opens, encodes and reaps run on
  the router's existing off-clock threads.
- **#7 (encode once).** At most one HEVC encoder per (bus, format, settings), shared. Audio is
  never encoded twice: a follower carries its parent's packets.
- **#10 (bounded).** Followers add at most one router output per cast output. Their windows use
  the registry's bounded peer queues; withheld windows are dropped, never queued. Encoder
  count stays capped by `max_encoders`; the `cast-hevc` principal is capped by
  `max_per_principal` like any other.
- **Never degrade a requested take.** A follower never delays, refuses or alters its parent's
  take, audio or labels.

## Tests

- Slice 1: hvcC/codec-string golden bytes vs FFmpeg; fail-closed CRA, duplicate-set and
  multi-layer cases; tap publication from a real libx265 IDR; HEVC Annex-B framing; ladder
  never mixes codec families.
- F2: a follower's audio equals its parent's packets for every window, including across a
  routed-audio crossfade; a parent gap withholds the follower window with a loss.
- F3: a take on the parent moves the follower to the same bus; both cut at one tick when
  warm; a slow follower open never delays the parent and the follower is withheld until it
  lands at a RAP; two cast outputs on the same bus share one HEVC encoder.
- F4 (chaos/soak): HEVC admission refused, hung open, dying encoder: the parent is untouched,
  the follower is unaligned and its subscribers end; take churn (200 takes) never exceeds
  one encoder per key and never offers a follower window whose bus differs from the
  parent's at that tick.
