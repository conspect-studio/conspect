# Audio routes and output slots

This is a configuration reference, not a commissioning procedure. It describes
validation in `multiview-config`; transport support and runtime availability can
impose additional restrictions.

## Audio routing

`[audio]` is optional. `sample_rate_hz` is a required positive integer in Hz;
`routes` defaults to an empty list. Each `[[audio.routes]]` entry has these fields:

| Field | Meaning and validation |
| --- | --- |
| `input_id` | Required, non-empty managed source ID. It must name a declared source and occur at most once in `audio.routes`. |
| `channels` | Required tagged table. Its `kind` is `mono`, `stereo`, or `five_point_one`. |
| `target_track` | Optional discrete track name. If present it must be non-empty, unique among routes, and not `prog`, which is reserved for the program bus. |
| `language` | Optional language tag for the discrete track. If present it must not be empty; this validator does not enforce ISO-639 syntax. |
| `title` | Optional track title. If present it must not be empty. |
| `include_in_program_bus` | Boolean, default `false`. Includes the input in the program mix. If any route requests inclusion, at least one included route must be unmuted. |
| `gain_db` | Floating-point gain for the program contribution, default `0.0` dB (unity). It must be finite. |
| `mute` | Boolean, default `false`. A muted route contributes silence to the program bus; its discrete track remains declared. |

Unknown fields in an audio route or the `[audio]` block are rejected. When
`[audio]` is absent, the selectable track universe contains only the implicit
program track `prog`: a selection naming a discrete track is rejected. This
schema validation does not by itself prove that an audio source is producing
signal.

## Output audio

An output may use its `audio` selection table or `[[outputs.slots.audio]]`, but
not both when the slot list is non-empty. An empty slot list behaves as absent.
The first slot is the program mix and must not name `track`. Every later slot
must name a distinct declared `target_track`. Optional slot `channels`,
`sample_rate`, and `codec`, when supplied, must be `2`, `48000`, and `aac`
(case-insensitive), respectively. On the first slot only, `bitrate_kbps`
(32–320) selects the AAC bit rate of the program mix for that output; absent
means the default of 128. Outputs that select the same rate share one encoder,
and a configuration may select at most 8 distinct rates. It is rejected on
later slots and on outputs that do not carry AAC (WebRTC, WHIP, NDI, AES67,
display). `language` is optional; the slot validator
shown in `output_format.rs` does not impose a language syntax rule. `name` is
an optional menu label (1–64 characters, no control characters or double
quote, no leading/trailing space) used as the `EXT-X-MEDIA` `NAME` of that slot's HLS/Cast audio
rendition; absent, the track's title (or `Track N`) / `Program` is used as
before. A program-only plain HLS output muxes audio into the video (no `EXT-X-MEDIA`), so the label shows only where separate audio renditions exist (Cast, or HLS with tracks); the same label also titles the stream in other mux outputs. Names within one master are made unique deterministically (a repeat
gets ` (n)`, n being its one-based position) and quotes/newlines are stripped.

The separate `outputs.audio` table has `mode = "program"`, `"auto"`, or
`"tracks"`. `program` carries the program bus; `tracks` requires a non-empty,
unique list of declared names (including `prog` if selected). `auto` resolves
the program plus declared discrete tracks, subject to transport capacity.
Output medium limits apply independently: for example WebRTC, WHIP, NDI,
display and AES67 allow one audio slot, while Cast allows up to 16. A selected
track unsupported by the output capability is rejected.

### Mix-minus returns

`exclude` turns the output's program audio into a return feed for remote
contributors: the program mix without the named sources, so a contributor does
not hear itself delayed.

```toml
[outputs.audio]
mode = "program"
exclude = ["phone_a"]
```

The return is summed from the same sources, gains, mutes, live routing changes
and crossfades as the program, on the same samples; it is never computed by
subtracting from the encoded program. It gets its own loudness normaliser.
Each id must be a declared source and may appear once, the selection must carry
the program bus (`program`, `auto`, or `tracks` naming `prog`), and `exclude`
cannot be combined with `slots.audio`. A discrete track fed by an excluded
source (a `media_player` source matches every source bound to the same player)
is never carried: listing it in `tracks` is refused, and `auto` leaves it out.
`exclude` is refused on `webrtc` and `whip_push` outputs, which carry no audio
stream yet, and on `ndi`, `aes67` and `display` outputs, which take the programme
PCM directly; a return viewer uses a muxed output's MoQ or WHEP preview.
Outputs naming the same set (in any
order) share one mix and encoder; a document may declare at most 8 distinct
sets. Excluding a source that is not on the program bus gives exactly the
program. The return replaces the program on every muxed stream of that output
and on its MoQ and WHEP previews (`/preview/outputs/{id}/moq`, `.../whep`),
which keep the output's per-object authorization. Adding or changing `exclude`
takes effect on the next run. Design: [mix-minus-returns.md](../architecture/mix-minus-returns.md).

## Output subtitle slots

`[[outputs.slots.subtitle]]` declares one subtitle rendition. Fields are:

- `format`: `webvtt` (default), `cea608`, or `dvb`. The currently built
  combination is WebVTT on plain HLS or Cast, up to eight slots. LL-HLS
  WebVTT is not built. Other medium/format combinations are rejected as
  unsupported or mismatched.
- `language`: optional; if present, 1–35 ASCII letters, digits or hyphens.
- `name`: optional menu name; at most 64 characters, with no control characters
  or double quote. The effective label is `name`, otherwise `language`,
  otherwise `Subtitles N` (one-based); labels must be distinct per output.
- `source`: optional declared source ID whose captions this slot carries. An
  unknown ID is rejected. Absent means unpatched and the rendition stays empty.

Source: `crates/multiview-config/src/audio.rs`, `output_format.rs`, and
`lib.rs` (`validate_audio`). Configuration examples and runtime behaviour are
not verified by this reference.
