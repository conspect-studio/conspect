# Per-source contributor tally (#1070)

A contributor (an Android phone publishing by WHIP, holding a contributor
session) must be told whether **its own source** is on programme, on preview,
or not used, and whether it is heard. Before this note the only tally targets
were `TallyTarget::Tile{index}` and `Element{name}`, and the tally mirror was
fed by operator overrides and external buses, not by what the engine shows.

## What the state is derived from

Only engine readbacks that are already published wait-free, sampled off the
output clock every 200 ms (`source_tally::run_sampler`):

| Readback | Gives |
|---|---|
| `SwitcherSnapshot::tally` + keyer definitions | M/E programme picture: PGM, the incoming source once drawn (MIX p > 0, a DIP past its switch point), keyer fill/key on air; preview: PVW and keys going on next |
| `EngineTick::sources` | the sources the programme canvas composited this tick (cell-bound), and their lifecycle |
| `RoutingLive` (output routing readback) | each routed output's on-air feed (`src:`, a cell, a stored layout, PVW) and pending take, and its audio label |
| the audio routing document | which sources contribute to the programme bus (`include_in_program_bus && !mute`) |

Operator labels and external tally buses are not inputs.

## Rules

- **on_programme**: the picture is part of what an output delivers now.
  `programmes` names each: `main` (with an M/E, the M/E programme tally; with
  none, a cell of the programme canvas) and `output:<id>` for a routed output
  showing it directly, in a cell, or in a stored layout. With several outputs,
  any one is enough; the list says which.
- **on_preview**: not on programme, and on the M/E PVW tally or the pending
  target of a routed take.
- **not_used**: otherwise.
- **unknown**: no engine readback, the tick has not advanced for 2 s, the
  source is not on this run, or its signal is lost (`NoSignal`,
  `Reconnecting`: the picture shown is a slate). A `Stale` source keeps its
  state: its last-good frame is what is on air. Never a stale on_programme.
- **audible** (a flag): with an M/E, the source is PGM (or the incoming source
  of an AUTO) and contributes to the programme bus (ADR-0104 §4: programme
  audio follows programme); without, it contributes to the programme bus. A
  routed output carrying `src:<id>` audio also counts. Heard but not seen is
  `not_used` + `audible: true`. False when unknown.

## Delivery

`GET /api/v1/sources/{id}/tally`, `text/event-stream`:

- On connect (and on reconnect, `Last-Event-ID` or not): one `tally` event,
  `retry: 2000`, `id: 1`.
- A `tally` event on every change, `id` increasing.
- `: hb` every second while nothing changes; a client treats 2 s of silence as
  unknown.
- Payload `{source_id, state, audible, programmes}`; names only.
- Authorization: a contributor session (`ContributorAuthority`, implemented by
  the account-grant store) for exactly that source, else a control-plane
  principal with Read on that object. Another source: 403; unknown or revoked
  token: 401; ended session: 410.
- The contributor session is re-checked every 5 s: ended gives
  `event: ended {"reason":"session_ended"}` and the stream closes; revoked
  closes it (the next connect gets 401).

## Isolation

The sampler reads latest-state slots and stores only; it never awaits the
engine, and the board is a `watch` channel replaced only on change. A slow SSE
client holds a receiver, never a lock the sampler needs.

## Not covered

- Multiple programmes: there is one, `main`; `programmes` already carries
  names so a second needs no wire change.
- Audio-follow-video breakaways beyond the M/E rule and per-output private
  audio buses other than `src:<id>`.
- The account-grant implementation of `ContributorAuthority` lands with the
  contributor-session store (`engine-uplink`).
