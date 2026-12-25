# Mix-minus return feeds (#1070 step 2, R3)

A remote contributor (an Android phone publishing camera and mic by WHIP into
a `webrtc` source) needs programme video plus programme audio **minus its own
source**, or it hears itself delayed. Several contributors each need their own
return. Per ADR-0107 the return plays over MoQ first and WHEP second.

## Configuration

One optional field on the existing per-output audio selection:

```toml
[[outputs]]
id = "return-a"
kind = "hls"            # any AAC output; its windows feed MoQ preview
# ...
[outputs.audio]
mode = "program"
exclude = ["android_a"]
```

`exclude` names declared source ids. Absent or empty means today's programme,
byte for byte. An unknown, empty or repeated id is rejected at load. It is
only meaningful where the output carries the programme slot (`program`,
`auto`, or `tracks` naming `prog`). At most 8 distinct exclusion sets per
document (`MAX_RETURN_BUSES`); the set is order-insensitive, so two outputs
naming the same sources share one bus.

## Where the return is computed

On the bake consumer, inside `ProgramBus::mix`, in the same pass that sums the
programme. For each registered return the bus sums every strip whose input id
is not excluded, with the same per-sample gain, ramp envelope and cross-fade
strips the programme uses at that instant, then hard-limits. Consequently:

- gain, mute (gain 0), live routing PUTs, switcher selections, member join or
  leave, and source hot-swap (`repoint_crossfade` keeps the input id on both
  strips) apply to the return exactly as to the programme, on the same sample;
- excluding a source not on the bus yields exactly the programme mix;
- nothing is subtracted from an encoded or limited programme.

Each return then has its own `LoudnormProcessor` (state per bus), so a return
equal in PCM to the programme stays equal after normalisation.

Mix catch-up across shed ticks (`tick_to` spanning several ticks, or the
switcher's two-part mix) appends to each return's accumulator; the consumer
takes the accumulated block once per surviving tick, so a return always has
the same frame count as the programme block of that tick. The accumulator is
capped at one second of frames and drops oldest; in production it is drained
every tick.

## Takes and routed audio on a return output (review F1)

A take, route change or explicit audio choice gives an output a private AAC
bus (ADR-0108 §5). On a return output that bus must never deliver an excluded
source, so the routed-audio manager knows each return output's return index
and its excluded bus strips (`set_audio_mix_minus`), and resolves every choice
against them:

- `Program` (also reached through `Follow` on Program/Clean, a layout whose
  audio is the programme, fallbacks, failure exits and the return path) reads
  that output's **return** PCM: the same post-loudnorm block its return stage
  encodes that tick. A crossfade from or to Program mixes the return. When the
  return PCM is missing or not one tick long, the bus gets **silence**, never
  the programme.
- `Source(id)`, `Preview`, `Track` and `Follow` on a source or cell are
  **silence** when the resolved strip is excluded. Aliases are compared on the
  bus strip, so a `media_player` source matches its player. Other sources are
  unchanged. The choice is accepted rather than refused: an operator take of a
  whole picture must not fail because its audio is the contributor's own, and
  silence is what a mix-minus implies for that contribution.
- Settling and the move back target the binding's own stage (dispatcher key
  `None`), which for a return output is its return stage, not stage 0. Because
  the private bus coded the return PCM, the "both encoders coded the same
  signal" rule of the return at `G'` still holds.
- A return output's private bus is never shared as a steady encoder (#783):
  its PCM depends on its exclusion set.

## Encoding and transport

**MoQ / AAC (primary).** Each return is one more stream of the single program
`AudioRenditionEncoder`, opened before the clock starts after the tracks and
bit-rate renditions, at the programme's settings (same frame size, time base
and AudioSpecificConfig, which is checked). Its packets are a further
dispatcher stage. An output with `exclude` reads that stage as its programme
slot, as #151 bit-rate stages already do, and the dispatcher re-labels it as
the output's `Audio` stream. The effective-output registry therefore
describes and leases the return for that output, and MoQ preview of the
output (`/preview/outputs/{id}/moq`) carries it with no further change; every
other AAC mux of that output (HLS, SRT, cast) carries it too. Outputs sharing
an exclusion set share the stream. `exclude` lives on `[outputs.audio]`, and
an output may not declare both `audio` and `slots.audio`, so a return never
combines with a slot-0 `bitrate_kbps`: there is one stream per set, at the
primary rate. A return output's effective binding names its own bus
(`main/return-<n>`), so a MoQ family, which groups by bus, never offers a
return as a rung of the programme ladder, and the Program scope never
resolves to it.

**WebRTC / Opus (fallback).** The WHEP preview of an output
(`/preview/outputs/{id}/whep`) otherwise gets the shared programme Opus. With
returns, the run publishes one bounded drop-oldest `ProgramAudioSlot` per set
into a `ReturnAudioTaps` registry that the cli shares with the WHEP provider.
The registry is keyed by configured output id and covers fixed and rate-lane
outputs. The bake consumer pushes each return's post-loudnorm block into its
slot next to the programme-tap push. The encode pump drains every return slot
and opens one Opus encoder per return only while a session hears it. An
`Output(id)` session whose output declares `exclude` hears that return.
Programme sessions are unchanged.

**WebRTC programme outputs (`webrtc`, `whip_push`).** These outputs carry no
AAC stage, so a return reaches them as Opus. For each such output that names a
set, the run spawns one pump thread (`webrtc_return_audio`). The bake consumer
hands it the same post-loudnorm return block, together with the block's
first output-timeline frame, through a bounded `try_send` of 16 blocks. A full
queue drops the block. The pump Opus-encodes the block and pushes
`EgressMedia::Audio` samples onto that output's own egress sink, next to the
video its runner pushes. As a result, `POST /api/v1/whep/{id}` and the WHIP
push both carry the return.

The RTP timestamp is the bus sample position, a pure function of the tick
counter, plus the Opus PTS within a contiguous run. It therefore shares its
origin with the video's 90 kHz stamps. After a dropped block, the encoder
restarts at the next block's position instead of sliding.

Measured sound-versus-picture offset (`webrtc_return_audio` test
`a_sound_lands_on_its_timeline_frame_at_start_and_after_a_restart`): FFmpeg's
libopus encoder returns packet PTS already shifted by its `initial_padding`
(the first packet of a run is stamped -312 samples, 6.5 ms before the run's
first frame). RTP carries no pre-skip, so a receiver plays the decoded
lookahead from that earlier stamp and every sample lands on its own timeline
frame. A tone onset is heard 2 samples (0.04 ms) after its frame at the start
of a run and again after a gap restart: constant, never accumulating.

A `webrtc` or
`whip_push` output without `exclude` carries video only, and says so: the
one source of truth for "this output sends audio" is its egress feed's
`produces_audio` flag. It is declared when the pipeline is built (and again
when program audio is enabled), before any WHEP or WHIP endpoint is served,
from the same predicate the engine uses to spawn the pump: an exclusion set,
program audio on, and an Opus encoder in the build. A viewer or push that
negotiates before the engine starts therefore already gets live audio; the
first Opus reaches it on that session when the pump starts. The flag is
cleared only when that output's pump cannot start or its encoder fails, and
set again when the encoder opens. A connected push is never torn down by the
flag: it keeps its video (logged once) and picks the audio up at its next
reconnect. The WHEP answer
then answers a viewer's audio m-line `inactive` (mid and BUNDLE kept) and the
WHIP push offer has no `m=audio`. That includes `mode = "program"` without
`exclude`: plain WebRTC outputs carry no programme audio today (a tracked
gap). NDI, AES67 and display
outputs still refuse `exclude`, because they read the programme PCM directly.

## Invariants

- #1: no new work on the output clock; the mix stays on the bake consumer,
  a bounded O(strips x returns x frames) loop with no I/O or locks.
- #10: return audio reaches viewers only via existing bounded hand-offs (the
  audio worker's bounded job queue, the registry's bounded subscriptions, the
  drop-oldest WHEP ring). A stalled return viewer loses its own media.
- Stamps: return packets come from the same sample counter as the programme
  (the encoder's accumulated samples), never a wall clock.
- Bounded: at most 8 return buses; with none configured the mix loop, jobs
  and dispatcher stages are unchanged (no cost).
- Authorization: unchanged. MoQ and WHEP output scopes still authorize the
  output id per object before any demand.

## Not covered

A live config edit that adds or removes an `exclude` is a restart, like a new
bit-rate stage. A `media_player` alias in `exclude` is resolved to its player
channel at run start only. `webrtc`/`whip_push` programme outputs still carry
no programme audio stream unless they declare `exclude` (separate gap). A `WhepScope::Program` session
always hears the programme, never a return. The WHEP preview's picture is the
programme canvas for every output scope (unchanged); only its audio is the
return. The WHEP tests prove the tap and Opus boundary plus the provider's
selection, not a full ICE/DTLS peer.

## Tests

Distinct tones per source; Goertzel energy per frequency on decoded audio
from windows delivered through the production MoQ `AuthorizedFeedFactory`
(AAC), and on the WHEP return taps after an Opus encode/decode. Two returns at once, mute and gain change,
source loss and return, programme equality when excluding an absent source,
bounded memory and unchanged output-tick count with a stalled viewer.
