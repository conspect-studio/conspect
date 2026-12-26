# Per-source contributor tally (#1070)

A contributor (an Android phone publishing by WHIP, holding a contributor
session) must be told whether **its own source** is on programme, on preview,
or not used, and whether it is heard. Before this note the only tally targets
were `TallyTarget::Tile{index}` and `Element{name}`, and the tally mirror was
fed by operator overrides and external buses, not by what the engine shows.

The principle: **say only what we know.** When the readback cannot prove a
state, the answer is `unknown`, never `not_used`.

## What the state is derived from

### What the engine drew

Each composite records what it actually placed
(`CompositedFrame::drawn`, `multiview-engine` `Drawn`):

- `sources`: ids whose **own picture** was placed with a non-zero weight:
  - a layout cell with a real frame (not a slate) at opacity > 0;
  - the incoming picture of an AUTO with a fresh frame, from its first
    contributing frame (MIX p > 0, a DIP past its switch point, a WIPE whose
    edge has moved) to its last, on both the grouped (key-changing) path and
    the plain path, including a no-M/E overlay dissolve;
  - the stinger clip's player while it has a fresh frame.
- `keyers`: a bitmask of the keyers drawn at weight > 0 (resolved to fill and
  key ids through the keyer definitions).
- `missing`: ids selected with a weight whose picture is not there (a cell's
  slate, an incoming or stinger source without a fresh frame).

An adopted late off-clock result carries the record of the job it came from.

### How it reaches the control plane

The clock's `TickRecorder` turns each frame into the `EngineTick` it
publishes:

- a `DrawnHistory` of the last 16 distinct drawn sets, copied only when the
  set changes, so a steady tick allocates nothing;
- `composed_tick`, which a last-good repeat does not advance.

The sampler runs every 100 ms (`run_sampler`). It unions every set since its
last read, so a one-frame appearance between two samples is not lost. If it
fell more than 16 changes behind, it records a **gap**.

### Other readbacks

| Readback | Gives |
|---|---|
| `SwitcherSnapshot` + keyer definitions | PVW tally (PVW source, keys going on next), PGM source, incoming source while in flight |
| `SwitcherControl::applied_tick` | the switcher is still applying ticks |
| `EngineTick::sources` | lifecycle of the programme canvas's sources |
| `RoutingLive` | each routed output's on-air and pending feed, and its current and pending audio label |
| audio routing document | which inputs contribute to the programme bus; `target_track` → input id |
| accepted sources | the run's source ids; `media_player` sources' player ids (aliases) |

Operator labels and external tally buses are not inputs.

## Rules

- **on_programme**: the source's own picture was drawn on programme `main`
  since the last sample, or a routed output's on-air feed shows it directly:
  `src:<id>`, or a cell input bound to it. `programmes` names each one: `main`
  and `output:<id>`.
  - **Every routed output is a viewer output.** The routing readback cannot
    tell an output that goes to air from a monitor, so none is assumed a
    monitor; only the preview bus is a monitor feed. A routed
    `program`/`clean` output shows what `main` shows.
  - **Stored layouts on an output** (`aux:<id>`, on air or pending): control
    has no per-cell drawn readback for a routed layout and no lifecycle for
    its sources, so it cannot prove a cell drawn. Its bound sources (from the
    layout landed on the output, else the library) read `unknown`, never
    `not_used`; a source also drawn on `main` stays `on_programme` there.
  - **An unreadable stored layout** on an output (on air or pending) could
    bind any source, so every source not on programme reads `unknown`; no
    per-source guess. Unreadable means one of:
    - the library cannot be read (load failed, database busy), or its new
      revision is still loading;
    - the layout's body does not parse;
    - the id is not in the library and no body has landed on the output.

    Each layout and reason is logged once, and once more when it is readable
    again.
  - **Library reads.** The sampler reads the library only while a stored
    layout is routed and its body has not landed, and only while the copy is
    provably current:
    - the accepted snapshot, parsed once per snapshot;
    - else the repository, cached by its write revision and loaded on a
      helper thread, never the sampler's. A failed load is retried after
      1 s. A store without a revision is never cached or queried by the
      sampler: its layouts are unreadable.
  - **Covered cells.** A cell fully covered by another cell or a keyer still
    counts as `on_programme`; occlusion is not proven. Over-reporting to the
    person on camera is the safe side.
- **on_preview**: not on programme, and either on the M/E PVW tally or the
  pending target of a routed take.
- **not_used**: neither, and nothing was missed.
- **unknown**: any of:
  - the engine has not composed a new frame **and**, with an M/E, the switcher
    has not applied a tick, for 500 ms (`STALE_AFTER`) — a repeated last-good
    frame does not count as fresh;
  - the source is not on this run;
  - its signal is lost (`NoSignal`, `Reconnecting`);
  - it was selected with a weight but its picture was missing (a slate);
  - a keyer on air (weight > 0) had no picture to draw, or its fill or key
    reads `Reconnecting`/`NoSignal` (a held last-good pair; a stale one is
    still its own picture and stays on programme);
  - it is bound in a stored layout on a routed output (see above);
  - the sampler hit a gap, unless the source was seen drawn;
  - the session authority has been unavailable 3 times in a row (see
    Delivery).

  A `Stale` source keeps its state: its last-good frame is what is on air.
- **audible** (a flag, false when unknown). The source is audible when either
  of these holds:
  - **Programme mix.** It is in programme `main`'s mix:
    - with an M/E: it is the PGM source, or the incoming source over the whole
      fade (both ends of a crossfade are heard), and its route contributes to
      the programme bus;
    - without an M/E: its route contributes to the programme bus.
  - **Routed output.** A routed output carries it directly:
    - `src:<id>`;
    - `track:<name>`, via that route's `input_id`;
    - `preview`, via the PVW source;
    - while an output's audio change lands, both the outgoing and the incoming
      source: a pending take's audio choice, and, once the crossfade is
      staged (the engine label then already names the destination), the
      engine's `audio_outgoing` labels until the fade completes.

  Heard but not seen is `not_used` + `audible: true`.
- **Returns (mix-minus).** A return output carries the programme minus its
  exclusions, so anyone heard in a return is already audible in programme; a
  return adds nobody. A return output taken to `src:<id>` counts like any
  direct output. A return never lights `on_programme`.
- **Aliases.** A `media_player` source and its player id name the same picture
  and sound, matched both ways.

## Hold time and delay

- `on_programme` and `audible` are held for **1 s** (`HOLD`) after they were
  last true, so a person sees a short appearance. The hold also covers a
  crossfade's audio tail. `unknown` is never held over: it shows at once and
  clears the hold.
- Worst-case delay from a source's first drawn frame to its `tally` event:
  - one output tick (the frame publishes);
  - plus one sample period (100 ms);
  - plus the stream's wake-up on the board's `watch` change (immediate).

  That is ≈ 140 ms at 25 fps. Measured in `source_tally_engine.rs` by the
  real-engine tests:
  - a one-frame DSK appearance between two samples is reported;
  - the hold releases at exactly `HOLD`.

## Delivery

`GET /api/v1/sources/{id}/tally`, `text/event-stream`:

- **Connect.** On connect (and on reconnect, with `Last-Event-ID` or not): one
  `tally` event, `retry: 2000`, `id: 1`.
- **Changes.** A `tally` event on every change, `id` increasing.
- **Heartbeat.** `: hb` every second while nothing changes; a client treats 2 s
  of silence as unknown.
- **Payload.** `{source_id, state, audible, programmes}`; names only.
- **Authorization.**
  - A contributor session (`ContributorAuthority`, implemented by the
    account-grant store) for exactly that source, else a control-plane
    principal with Read on that object.
  - Another source: 403. Unknown or revoked token: 401. Ended session: 410,
    with `detail` set to the reason slug.
- **Re-checks.** The credential is re-checked on its own 2 s timer
  (`REAUTH_EVERY`), for contributor sessions **and** control-plane keys:
  - **Ended session:** `event: ended {"reason":"<slug>"}`, then the stream
    closes. Slugs: `user-stopped`, `operator-ended`, `member-removed`,
    `engine-unlinked`, `organisation-ended`, `account-ended`, `taken-over`,
    `session-ended`.
  - **Replaced** by a newer stream of the same holder and source at the
    holder's limit: `event: ended {"reason":"replaced"}`, then the stream
    closes.
  - **Revoked or forbidden credential:** `event: ended {"reason":"revoked"}`,
    then the stream closes. A revoked stream is never left open.
  - **Authority unavailable** 3 times in a row (`UNAVAILABLE_LIMIT`): the
    stream reads `unknown` and stays open. The next successful check restores
    the tally.
  - A check is a read: it must not hold, extend or ping the session's redial
    grace.
- **Limits.** At most 4 open streams per holder (a contributor token, keyed
  by a hash; a control key by its id) and 512 per node; more get 429
  `too-many-streams`.
  - **Replacement.** A holder at its limit that opens a stream for a source
    it already streams (a client reconnecting before its old connection
    closed) replaces its oldest stream of that source instead: that stream
    gets `event: ended {"reason":"replaced"}` and closes. A different source
    still gets 429.
  - **`replaced` is terminal.** A client must not reconnect automatically
    on it: another connection of the same credential took its place.
  - **Bound.** A stream younger than 10 s (`REPLACE_MIN_AGE`) is never
    replaced; the newcomer gets 429. Clients that ignore the contract and
    reconnect on `replaced` cannot evict each other faster than that.

## Isolation

- The sampler reads latest-state slots, an atomic and stores only; it never
  awaits the engine.
- The board is a `watch` channel replaced only on change. A slow SSE client
  holds a receiver, never a lock the sampler needs.
- On the clock, the recorder compares the drawn set with the last one and
  allocates only when it changed.

## Contributor authority

The account sessions (`account_grant::AccountGrants`) implement
`ContributorAuthority`, installed with the store
(`AppState::with_account_grants`). A `ces1.` publish session (camera or mic)
reads the tally of exactly the object it publishes; a play session, another
object or a guessed token is refused. The check is a pure read (it never ends
an echoing play, binds a leg or touches the redial grace). An ended session's
stream gets `ended` with the session's own reason slug (`taken-over`,
`revoked`, `member-removed`, ...) and closes.

## Not covered

- Multiple programmes: there is one, `main`; `programmes` already carries
  names, so a second needs no wire change.
- Occlusion: a fully covered cell counts as on programme.
- DVE transitions: the engine's transition styles are MIX, DIP and WIPE
  (`multiview-engine` `TransitionStyle`). A DVE exists only as a switcher
  descriptor capability (`multiview-core` `switcher::descriptor`) and the
  engine never draws one, so no DVE incoming source can be tallied. When the
  engine gains a DVE, its incoming picture must be recorded in `Drawn`
  from its first contributing frame like the others.
- Stored layouts on routed outputs read `unknown`, not `on_programme`: there
  is no per-cell drawn readback for a routed layout (see Rules).
