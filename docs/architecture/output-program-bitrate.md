# Per-output program audio bit rate (#151, R3)

`[[outputs.slots.audio]]` slot 0 gains an optional `bitrate_kbps` (32..=320).
Absent means the run's program setting (128 kbit/s today). Codec, rate and
layout stay AAC-LC, 48 kHz, stereo, as the slot validator already requires.
Refuse the field where the engine could not honour it: slots after the first
(discrete tracks share one setting), and media without an AAC program stream
(WebRTC, WHIP, NDI, AES67, display). Never accept and ignore it.

## Encoders

Resolve once, before the clock starts. The run's program encoder stays open as
stage 0 whether or not an output selects it, so the stage layout and the
discrete tracks' settings do not depend on the outputs. Each other distinct bit rate opens one more
encoder, shared by every output that selects it; an explicit value equal to
the default is stage 0. At most 8 distinct rates per document, checked by
config validation. An encoder that cannot open fails the run at start, as the
program encoder does.

The existing audio worker encodes every rendition from the same post-loudnorm
block in the same job. No second mix, no new thread, queue or engine-tick
work (#1, #10). All start at sample 0 with the same frame size, so timestamps
and watermarks advance in lockstep and a rendition cannot hold back another
output's window. Cost is one AAC encode per distinct rate on that worker.

Extra stages do share the dispatcher's staging budget (16 windows or 512
packets over all base stages) with everything else that run encodes. Program
plus 8 extra rates emits about 420 audio packets a second. From 25 frames a
second up the 16-window limit is still reached first, so the stall tolerated
before a shed is unchanged. Below that it shrinks: at 4 frames a second, from
4 s to about 1.2 s. Overflow keeps its existing behaviour, a counted shed and
resync, never a wait. Declared discrete tracks already have the same cost.

## Identity

Dispatcher stages are: 0 program, 1..=T discrete tracks, then the extra
program renditions. In flight, an extra rendition is tagged `AudioTrack(T + r)`
so it is never mistaken for a declared track (`< T`) or the program.

A binding keeps `audio_tracks` in its declared meaning, where 0 is "the
program slot", and gains `program_stage`, the stage that feeds the slot. When
the dispatcher copies a window for a binding it reads `program_stage` and
restores the `Audio` tag on that copy only. Everything after that point (mux,
registry, followers, routed moves, loss reports) sees one ordinary program
stream. Discrete tracks are never aliased by format.

Each sink, registry descriptor and rate lane is seeded from the parameters of
its own stage, so advertised bandwidth matches what it carries. A cast codec
alternative and an optional preview use their parent output's stage.

## Routed audio (ADR-0108)

A take moves an output to a private encoder and later back. Private encoders
open with the output's selected rate, and must reproduce the program's
`AudioSpecificConfig`. AAC configuration does not depend on bit rate; opening
an extra rendition whose configuration differs from the program's fails the
run at start, so one expected configuration is valid for every output. Two outputs may share a
steady routed encoder only when their bit rates are equal as well as their
source: AAC configuration bytes do not contain the bit rate, so comparing them
alone would silently merge two rates. Fallback and return land on the output's
own rendition.

## Proof

Real encoders on non-silent content: distinct measured rates, equal timestamps,
one encoder per distinct rate, EOF tails. Dispatcher: an output receives only
its stage, tagged as program, across a take and back. Delivery isolation per
output is unchanged and stays covered by its existing tests. Routed outputs with different rates never join one
encoder. `ffprobe` on the segments of two outputs, using packet sizes because
stream bit rate metadata is optional. Without the field, one encoder opens and
output is unchanged.
