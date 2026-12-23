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
an exclusion set share the stream. A return combined with a slot-0
`bitrate_kbps` is rejected (one stream per set, at the primary rate).

**WebRTC / Opus (fallback).** The WHEP preview of an output
(`/preview/outputs/{id}/whep`) today gets the shared programme Opus. With
returns, the bake consumer also pushes each return block into its own bounded
drop-oldest `ProgramAudioSlot`; the WHEP provider keeps one lazily opened
Opus encoder per slot and fans it only to sessions of outputs with that
exclusion set. Programme sessions are unchanged.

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
no audio stream (unchanged; separate gap).

## Tests

Distinct tones per source; Goertzel energy per frequency on decoded audio at
the window-registry lease converted by the MoQ window converter (AAC), and on
the WHEP Opus encoder output. Two returns at once, mute and gain change,
source loss and return, programme equality when excluding an absent source,
bounded memory and unchanged output-tick count with a stalled viewer.
