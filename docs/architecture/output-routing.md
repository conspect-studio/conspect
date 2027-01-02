# Output routing: route anything to any output

## Monitor wall failed-factory fence (#799)

Risk class: R3. The wall's optional rendition worker shares source frame stores but runs its own cadence, compositor, and encoder. A failed open or encode must disable only that wall factory generation. On every later tick for that same generation, the worker must check the failure fence before composition; it must not spend compose CPU or allocations on discarded pictures. A newly published factory generation may retry. Cell edits within the failed generation do not retry it. Cell-set changes on a healthy session retire its registration and leases before the next generation publishes its dependencies.

This fence does not change the wall clock, source demand, program output, cadence, PTS, or viewer policy. The wall remains warm at cadence while healthy, including with no viewers; this preserves current readiness and is not an idle-viewer power optimization. Viewer-dependent duty, buffer reuse, and unchanged-cell skipping require separate design and measurement. Do not infer cost or continuity from unit tests.

Required evidence before full acceptance: inject open and midstream failures and count subsequent compositions; prove zero compositions after disable and retry on a new factory generation; exercise held picture slots, cell edits, retirement, and authorized dependencies; compare CPU, allocations, sessions, and first-IDR at zero, one, and many viewers; run invariant #1/#10 chaos and soak; preserve paired before/after continuity and resource evidence. No such full evidence is claimed by this change. Production deployment requires the exact reviewed build on mda001 plus the deploy runbook's live service, UI, health, and media checks.

Design note for [ADR-0108](../decisions/ADR-0108-output-routing-matrix.md). Risk class R3: the change
touches invariants #1 (output clock) and #10 (isolation). Every claim about today's code cites
`file:line` on `main` at f5f2230e. Every claim about cost cites a command and a number. The spike
code ran in scratch and is not merged.

The operator, 2026-11-12:

> "how do I route a layout to an output? (and how do I route audio?)"

> "I asked for routing, in, around, through and out. I should be able to route anything to an output - preview, program, layout, VT, bars, source"

The operator, 2026-11-12 13:58 AEDT, on how routing must work (this governs the structure):

> "I'm still lost - we should be making this as absolutely efficient as possible.
> An encoder outputs to a bus, it might "end up" none, one, or more places.
> If an encoder output is routed to a HLS and an SRT output - then they are getting their input from the encoder outputs bus. If the output of the output has to change, it stops getting its input from the output encoders bus and starts getting it from somewhere else.
> Program will have a program bus - that probably will go to one or more encoders.
> Program has to be handled separately because if program is routed to an output, like HLS, that output isn't simply selecting the input to program, it's "take"ing program. And that might be a wipe, dissolve, or a straight input."

And earlier: "Why can't an output be routed seperately if it shares an encoder - I'm lost". The
answer in this design: it always can, because an output never owns an encoder.

The product contract: **every output has a selectable video feed and a selectable audio feed.**
A feed is one of these:

- the Program, Preview or Clean bus;
- any stored layout;
- any media player (VT);
- any generator (bars, solid, clock, timer);
- any single source.

The operator changes a feed live, from the UI and from the API. A change needs no restart and does
not disturb any other output.

---

## 1. What exists today

| Fact | Evidence |
| --- | --- |
| `OutputBus { Program, Clean, Preview }` and `OutputCrosspoint { output, program, bus }` exist in config | `crates/multiview-config/src/routing.rs:204-240` |
| A non-Program bus validates only when an M/E is declared | `crates/multiview-config/src/lib.rs:1635-1645` |
| Nothing at runtime reads `bus`: outside tests and config, no `OutputBus::Preview` or `OutputBus::Clean` appears in `multiview-cli`, `-engine`, `-output` or `-control` (grep). The desugar always writes `Program` | `crates/multiview-config/src/lib.rs:1596-1600` |
| Every output encodes the same composited, overlay-baked Program canvas. Encoders are keyed by codec name only (H.264 HLS and HEVC SRT get two encoders, one per codec) | `crates/multiview-cli/src/pipeline.rs:2820-2844`, `:7172`, `:7193-7206` |
| Program audio is ONE shared AAC encoder for all outputs. Discrete tracks are streams inside it | `crates/multiview-cli/src/pipeline.rs:5795`, `crates/multiview-output/src/sink.rs:724` |
| An output's `audio` selects the mixed bus, discrete tracks, or both (`OutputAudioMode::{Auto, Program, Tracks}`) | `crates/multiview-config/src/audio.rs:304-335` |
| Output CRUD is restart-class: every mutation is wrapped in `with_apply_restart` | `crates/multiview-control/src/routes/outputs.rs:185,254`, `crates/multiview-control/src/typed_resources.rs:57` |
| `apply-layout` swaps the ONE live canvas at the next frame boundary. It is Class-1 and targets no output | `crates/multiview-control/src/routes/mod.rs:756-942` |
| With `[switcher]` declared, startup rejects any canvas other than one full-canvas cell | `crates/multiview-cli/src/pipeline.rs:281-302`, `:2438-2440`; one M/E `me1` only, `crates/multiview-config/src/switcher.rs:48-55` |
| The PVW "bus" is a raw tile sample for the monitor. The code says a real PVW output "must instead own its own admitted compositor/rendition — this tap never composes or encodes" | `crates/multiview-engine/src/switcher_hook.rs:110-126` |
| Route takes exist for `video \| audio \| subtitle` (a cell, a bus channel, a discrete track, a layer). They have plan/take, an `Idempotency-Key`, BOLA checks on both ends, and Class-1/Reset-lite/Class-2 classes. There is no `output` kind and no `GET` of the routing state | `crates/multiview-control/src/routes/routing.rs:107-208`, `:225-252`, `:347-371`; `crates/multiview-control/src/routes/mod.rs:1418-1419` |
| Route takes have no correlated realtime outcome; the change rides the snapshot | `crates/multiview-control/src/realtime.rs:205-222` |
| `audio-routing` PUT applies program-bus gain, include and mute live (ramped). Discrete-track topology is `partial`/restart | `crates/multiview-control/src/live_apply.rs:100-150`, `crates/multiview-cli/src/audio.rs:863` |
| Every source with audio sits on the program bus as a strip: metered, but mixed at gain 0 unless included. So each source's clean per-tick block already exists | `crates/multiview-cli/src/pipeline.rs:17548-17572`, `:4431-4436`; `crates/multiview-audio/src/program.rs:386-395` |
| `AudioStore::read` advances the store's cursor, so a store cannot be read twice per tick | `crates/multiview-audio/src/store.rs:829-850` |
| Equal-power `GainRamp`, `ProgramBus::repoint_crossfade` and exact sample budgets from `SampleClock::total_at` exist | `crates/multiview-audio/src/mixer.rs:35`, `crates/multiview-audio/src/program.rs:233`, `crates/multiview-audio/src/cadence.rs:80`, `crates/multiview-cli/src/audio.rs:770-842` |
| A force-keyframe seam exists: `VideoEncoder::force_next_keyframe` makes the next frame an I picture (an IDR with `forced-idr=1`). Encoders run with B-frames off | `crates/multiview-ffmpeg/src/encode.rs:216,309-318`, `:149` |
| The HLS segmenter starts a new segment on every keyframe | `crates/multiview-output/src/sink.rs:1521-1527` |
| The take gate: `TAKE_PRIME_DEADLINE_TICKS = 50` and the `state_at(...).is_live()` freshness rule | `crates/multiview-engine/src/switcher_control.rs:57`, ADR-0104 §2 |
| The production output clock is a `tokio::spawn`ed task | `crates/multiview-engine/src/programset.rs:546` |
| The frame hook runs on the clock: `before_compose` and `after_compose` | `crates/multiview-engine/src/runtime.rs:244-251` |
| Decode size is the per-axis supremum over the cells that bind a source, routed layouts' cells, direct source routes and the M/E PGM/PVW selections (#469, §2.4); an unbound source decodes at 640x360 | `crates/multiview-cli/src/display_size.rs:72-93` |
| `migration::OutputCrosspoint` / `PacketRouter::move_sink` have no production caller. `RestampAccumulator` is used only by `crates/multiview-output/src/guarded.rs` | `crates/multiview-engine/src/migration.rs:145-235`, `crates/multiview-output/src/restamp.rs:40` |

**What "route audio to an output" can do today.** An output can carry one source alone, but only
as a discrete track. That source's route must set `include_in_program_bus = false` and its own
`target_track`, and the output must set `audio.mode = "tracks"`. Changing an output's `audio` needs
a restart. No transport except TS/RTSP-class can carry several tracks
(`crates/multiview-audio/src/capability.rs`). There is no per-output audio-follow-video. The only
audio-follow-video is the switcher's program source (`crates/multiview-cli/src/audio.rs:820-842`).

**Live on mda001** (read-only, 2026-11-12):

- Hardware: Xeon W-2133 (10 threads), RTX 4060 (driver 580.178.04), Quadro P2000 idle.
- The compositor backend is GPU (wgpu), per the journal.
- `nvidia-smi encodersessions` shows 5 NVENC sessions on the 4060: 1080p30 H.264 and 1080p30 HEVC
  (the two outputs), 720p15 H.264 (the wall), and two 720p H.264 (WHEP).
- NVENC utilisation is 21 %, GPU 11 %, and the process uses about 2 of the 10 threads.
- The canvas is 1920x1080 at 30000/1001.

---

## 2. The model

### 2.1 Feeds

```text
Feed  = Bus(program | preview | clean)        -- of M/E me1 (the only M/E)
      | Layout(layout_id)                     -- any stored layout
      | Source(source_id)                     -- any configured source, which includes
                                              --   media players (VT), bars, solid, clock,
                                              --   timer, graphics: they are SourceKinds already
                                              --   (crates/multiview-config/src/schema.rs:653)
AudioFeed = Follow                            -- default
          | Program                           -- the mixed program bus
          | Source(source_id)                 -- that source's own audio
          | Tracks([track names])             -- today's discrete-track selection
          | None                              -- silence
```

**Two layers of bus.** This is the top-level structure:

```text
 sources ─► PICTURE BUSES (raw NV12, on the tick)     ENCODED BUSES                       OUTPUTS
            program   (the M/E's result: cut/AUTO,    one encoder per distinct
                       later wipe/dip)                (picture bus, encoder settings)
            preview                               ─►  encoder ─► encoded bus ─┬─► HLS
            clean                                                            ├─► SRT
            src:<source id>  (source, VT, bars…)                             └─► MoQ / WebRTC / …
            aux:<layout id>  (a routed layout)
```

- **A picture bus carries frames, one per tick.** Program is one of them, and it is the **output**
  of the switcher: a CUT or an AUTO dissolve happens *on* the program bus. Every encoder fed by
  Program, and every output on those encoders, sees the transition as pictures.
- **An encoder reads exactly one picture bus and writes one encoded bus.** It is keyed by
  `(picture bus, encoder settings)`. An encoded bus has zero, one or many subscribers. With zero
  subscribers it lingers for 10 s (so a quick re-take does not reopen it), then closes and frees
  its session. That is invariant #7 as a structure: one encode per key, whatever the subscriber
  count. Program "going to one or more encoders" is several keys on the same picture bus; on
  mda001 today that is H.264 for HLS and HEVC for SRT.
- **An output is a subscriber of one encoded bus.** **Routing an output means moving its
  subscription** to the encoded bus for `(new picture bus, its own settings)`, at a keyframe of the
  destination, with continuous timestamps (§4). The encoder it leaves, and every other subscriber
  of that encoder, are untouched. If the destination encoded bus already exists, the take costs
  **+0 encoders**. Otherwise the engine opens the encoder off the clock, and the take costs
  **+1 encoder**. The only refusal for this reason is capacity (§7).
- **"On Program" and "source X direct" are different routes.** `{bus: program}` follows the
  switcher. `{source: X}` shows X and ignores the switcher. If Program currently shows X, the two
  outputs show the same picture now and different pictures after the next take. Tally and the UI
  keep them distinct (§8).
- **A route take on an output is a clean cut at a keyframe.** An output-level dissolve is not in
  scope: it would need both pictures inside one encoder (a picture mixer per output), and the
  operator asked for Program's transitions to reach the output, which they do because the
  transition is on the program bus.

VT and generators need no feed kind of their own. They already are sources, with a `TileStore` and
an audio store. The UI lists them in their own groups ("Players", "Generators") because the operator
names them separately.

### 2.2 Canvases

Every video feed is produced by a **canvas**: a `CompositorDrive` (`crates/multiview-engine/src/drive.rs:216`)
over the **same** source `TileStore` map Program uses (`catalogue_stores()`, `crates/multiview-cli/src/pipeline.rs:3253`).
That reuse is what makes it decode-once-use-many: a routed feed never opens a decoder.

| Feed | Canvas | Thread | Extra compose |
| --- | --- | --- | --- |
| Program | The Program canvas (unchanged) | Output clock | none |
| Clean | The Program canvas **before** the overlay bake (`item.canvas`, `crates/multiview-cli/src/pipeline.rs:7172`) | Bake consumer | none |
| Preview (planned) | A one-cell aux canvas bound to the PVW source | `routing-aux` (planned) | one 1-cell (identity or CPU blit in slice 1) |
| Source / VT / generator | A one-cell aux canvas, `fit = contain` | `routing-aux` | one 1-cell (often identity, §2.4) |
| Layout | An aux canvas of that layout's cells | `routing-aux` | one N-cell |

**A routed layout is a second canvas of the same Program, on the Program's clock. It is not a
second Program.** It composes tick T from the stores Program reads at tick T, then stamps its M/E
source store at the exact PTS for T + 1 so Program's read at T remains the prior picture. It is
encoded at the Program's cadence and stamped from the Program's tick counter. An ADR-0030 Program
owns its own `OutputClock` and its own seed. Two routed outputs on two clocks could never cut
frame-aligned between Program and a layout, and could not share one stamp sequence. The operator's
case is "the same show, another picture", so this design uses the shared clock. ADR-0030 is amended
(not superseded). Its separate-Program model stays the answer when an output needs a **different
cadence or canvas size** (for example a 25 fps or vertical output) and for passthrough programs.
Those are not the operator's request.

**The aux canvases do not run on the clock.** ADR-0103 proved that a second composite beside
Program costs the clock nothing when it runs on its own thread and shares only wait-free reads.
One difference matters here: the wall reads `store.slot().load()` (`crates/multiview-cli/src/monitor_wall.rs:246,492`), while
an aux canvas uses `read_at`, because it needs the cadence latch. `read_at` advances the latch
watermark, and §2.3 shows that this cannot change Program's selection. The single-reader wording
in the `crates/multiview-framestore/src/tile.rs` docs is updated in slice 1
(`crates/multiview-cli/src/monitor_wall.rs`, chaos tests `a_blocked_wall_worker_costs_the_output_clock_zero_ticks`
and `a_panicking_wall_worker_disables_only_the_wall`). This design generalises that pattern, with
three differences from the wall: aux canvases run at full cadence, they are tick-driven, and they
use the real compositor.

```text
                 decode threads (one per source, unchanged)
                          │ publish
                          ▼
              TileStore map (lock-free; shared)  ◄────────────── read_at(T.pts)
                │                    ▲                                   │
   output clock │ compose T          │ publish canvas T into            │
   (tokio task) ▼                    │ TileStore "layout:<id>" (§3)     │
   ┌────────────────────────┐        │                    ┌─────────────┴──────────────┐
   │ before_compose:        │        │                    │ routing-aux OS thread      │
   │   Tick T, then compose │─try_send(Tick T)──────────► │ for each ACTIVE aux canvas:│
   │   1 bounded try_send   │   (cap 4, drop on full)     │   compose(T)               │
   └──────────┬─────────────┘                             │ adopt takes at T (gate)    │
              │ hot queue (existing)                      │ publish to picture buses   │
              ▼                                           └─────────────┬──────────────┘
   bake consumer (existing): bake overlays                              │
     Program frame ──► Program encoders (shared, keyed by settings)     │
     Clean frame   ──► Clean encoder (only if some output selects it)   │
                                                                        ▼
      picture-bus slots (program, preview, clean, src:*, aux:*)
           └─► encoders keyed by (picture bus, settings) ─► encoded buses ─► subscribed outputs
```

In slices 1-2, the clock's only new duty is one `try_send` of a `Tick` (16 bytes) into a capacity-4
channel, in `before_compose`. Slices 3-4 add one more: the existing O(1) frame-boundary
`insert_store`/`remove_store` (`crates/multiview-engine/src/drive.rs:431,454`) for a `layout:` or `bus:` store, once when such a
store is activated or retired. That send never blocks. A full channel drops the tick and increments a counter
(§4.4 handles the gap).

**The tick goes out before Program is composed (#1156).** It went out after it until then, and only when
Program had a new picture. So a picture that Program missed cost every routed layout one too, and the time
Program waited for the GPU was taken from the layouts. What follows from the change:

- Both read the sources at `T.pts`. A source picture that arrives after the tick is shown one tick later,
  in the layouts as in Program. Before, a layout could still get it while Program was composed.
- The Preview selection for T is what the ticks before T committed. A take on T shows in a routed Preview
  from T + 1, always, and a take that T rolls back never shows.
- Aux never reads its own future-stamped M/E publication to advance the store's prune watermark.
  Program's read at T therefore retains the prior picture even when aux finishes first.
- A stored layout that is an M/E source has to be stamped for T + 1. Otherwise a fast pass could finish
  before Program reads its store, and Program would show sometimes this and sometimes the last one.
- Ticks that the clock catches up in a burst have no compose and are still not offered.

### 2.3 How many canvases, and on which device

- One `routing-aux` thread per run, and only while an aux canvas is active. It is an OS thread, not a
  tokio task, at lower scheduling priority than the clock (spike: `setpriority(+10)`).
- One-cell canvases (Preview, source, VT, generator) use the identity path or the CPU integer
  letterbox (§2.4), in every build. N-cell layout canvases (slice 3) use the run's compositor
  backend (`RunBackend::select`, `crates/multiview-cli/src/pipeline.rs:4140-4175`): wgpu on mda001 under slice 3's gate, the
  integer path in the default build (§7).
- At most `routing.max_aux_canvases` canvases are active at once (default 2; admission rule in §7).
- An aux canvas is **active** only while at least one output, or a layout-as-source bus (§3),
  selects it. An unselected feed costs nothing.
- Two outputs on the same feed share the canvas. Whether they share one encoder is decided in §4.3.

**Where aux work runs, relative to the Program clock.** Program protection is built into the thread
placement:

| Work | Runs on | Priority |
| --- | --- | --- |
| Program clock and compose | a `tokio::spawn`ed task on the main runtime, unchanged (`crates/multiview-engine/src/programset.rs:546`) | normal |
| Aux compose | one dedicated OS thread `routing-aux`, never a tokio task, never on the main runtime | `nice +10` (`setpriority` on the thread id) |
| Encode feed and take state machine | the existing bake consumer thread (`crates/multiview-cli/src/pipeline.rs:5953`) | unchanged |
| A newly opened encoder | its own `RenditionWorker` OS thread (`crates/multiview-cli/src/rendition_workers.rs`), opened off the clock and off the consumer | unchanged (the existing worker type) |

The aux thread never blocks the runtime the clock runs on. The planned move of the output clock to a
dedicated thread does not change any of this. A separate lane is also moving network work off the
main runtime; neither depends on the other.

What aux work shares with Program, and the bound on each:

| Shared resource | Bound |
| --- | --- |
| `TileStore` read path | Lock-free ring snapshot plus one relaxed `fetch_max` on the latch watermark (`crates/multiview-framestore/src/tile.rs:493-502`). Aux reads source stores at `T.pts`, matching Program's tick; if Program has already advanced the watermark to T+1 and the producer pruned T's frame, the aux read falls back to the earliest retained frame (`crates/multiview-framestore/src/tile.rs:592-640`). M/E layout stores are published at T+1 and aux does not self-latch them, so Program's T read retains the prior picture regardless of aux completion order. |
| CPU | One thread at `nice +10`. Slice 1: about 0 (identity) to 42 % of one core (1080p letterbox blit, §7) per active canvas. mda001 has 10 threads at about 20 % |
| Memory bandwidth | A 1080p NV12 frame is 3.1 MB; one blit reads and writes about 6 MB per tick (190 MB/s at 30 fps) |
| GPU queue | **None in slices 1-2.** First used in slice 3, under that slice's hard gate (§7) |
| Encoder sessions | +1 only when a take needs an encoded bus that does not exist yet, admitted against the probed NVENC budget (§7); closed after 10 s without subscribers |
| Program audio bus | Read-only use of the blocks it already produced (§5.2) |

### 2.4 A single source is a one-cell canvas, not a tile pass-through

A source's tile is decoded at the size of the cell that binds it (`crates/multiview-cli/src/display_size.rs:72`). Its colour
tag is the source's own, and its frames arrive at the source's cadence. Passing the tile straight to
an encoder would break three invariants:

- a tile smaller than the output would need an extra scaler (#6);
- a source tag that differs from the canvas tag would need its own conversion (#8, which fixes the
  colour order and handles range exactly once);
- a 25 fps source on a 29.97 output would have no cadence latch.

The compositor already does all three in one pass: scale-at-composite, the fixed colour pipeline,
and the latch-on-tick `read_at` (`crates/multiview-framestore/src/tile.rs:592-640`). So a single
source is a one-cell canvas with `fit = contain` (letterbox or pillarbox on the canvas background).

The cost, stated plainly. Today the decode size follows **only** the active Program layout: an
unbound source decodes at 640x360 (`crates/multiview-cli/src/display_size.rs:72-93`, `crates/multiview-cli/src/pipeline.rs:12718-12724`). Slice 1
therefore adds **aux sizing**: the control drain publishes into the existing `DisplayLayoutSlot` a
*sizing layout*, which is the Program layout plus one full-canvas cell per source an active aux
canvas binds. So `cell_pixel_size` takes the per-axis supremum over both.

**What the sizing supremum counts (#469).** A decode's size is the per-axis supremum over:

1. the cells of the live Program layout (the control drain, `DisplayLayoutSlot`);
2. the cells of every routed layout composing now (the output router, `AuxSizingSlot`);
3. every source routed to an output as a bare `src:<id>` feed, at the size it is composed at: the
   output's feed format, or the canvas (the output router, `SourceSizingSlot`, published only when
   the feed set changes);
4. the M/E's PGM and PVW selections as full-canvas cells (the switcher frame hook,
   `BusSizing`, published only when a resolved selection changes). PGM covers Clean (the
   pre-bake Program); PVW covers the incoming source of a MIX/DIP/WIPE in flight, which is the PVW
   selection for the whole transition.

Each publisher does one wait-free `SwapCell` store on a change and nothing per tick; the decode
threads poll the slots between packets and act through the same `SettleGate` and `Handover`
(make-before-break) as a layout change, so nothing new reaches the output clock (inv #1/#10).
A source that leaves every consumer returns to its cell size, or to 640x360, after the settle.

Lag, stated plainly: a source selected on PVW is full canvas before the operator cuts it to PGM
(PVW-first is the normal workflow). A source taken straight to PGM (a `select_program`, or a cut of
a PVW selected less than the settle ago) is drawn from its old, smaller decode for the settle
(1.5 s) plus the replacement's first keyframe (one GOP), then from the full-canvas decode; the cut
itself is never delayed. Direct routes behave the same way: the take lands at once, the decode
follows after the settle and one GOP.

Cost bound, stated plainly. Two numbers matter:

- **Demand** (what the sizing asks for at one instant): bus sizing names at most two sources (PGM
  and PVW); direct routes name at most one per routed source feed, and the router's feed set is
  bounded by `routing.max_encoders` plus one pending take per output (`sync_feeds`). Every name
  is a configured source, so demand never exceeds the configured source count.
- **Actual** (what runs): a decoder only shrinks after its new size held for the settle (1.5 s)
  and at least 5 s after its previous resize, so rotating selections faster than that keeps
  recently deselected sources at full canvas for up to about 5 s; a downsize whose reopen fails
  keeps the full-size decoder (host-scaled) until a later change succeeds or the source
  reconnects; and up to two replacement sessions run at once during handovers. The hard ceiling
  is therefore one full-size decoder per configured source plus two transient replacements.

`GET /api/v1/metrics/program` reports `full_canvas_decodes`: the number of running decoders whose
own output (the NVDEC fused resize, else the stream's coded size) is at least the canvas on both
axes. It counts actual decoders, including a retained one after a failed downsize and a software
decode at native size, not the host tile size; transient replacement sessions are not counted.

M/E layout sources (`layout:<id>`, #307 part 2; #485): the adapter (`me_layouts.rs`) publishes the
registered bodies' bound sources into its own sizing slot (a sibling of aux sizing) on register,
body change and unregister — change-only, never per tick; decodes read it with one lock-free
`SwapCell` load (`DisplayFollow::with_me_layout_sizing`). It holds one synthetic cell per distinct
bound source with the per-axis max size over that source's cells, so it is bounded by distinct
sources, not by the (uncapped) cell count. All registered bodies are sized, on a bus or not, since
each composes on the aux thread. A layout on PGM/PVW names `layout:<id>` in bus sizing; that
full-canvas cell binds no decoder, so the layout's own cells (drawn at the Program canvas) size
its sources. Unregistered, the sizes return after the usual settle.

The resize uses the existing make-before-break handover (`crates/multiview-cli/src/display_size.rs:1-17`):

- it settles in 1.5 s;
- it waits at least 5 s between two resizes of the same decoder;
- at most 2 handovers run at once, each holding a second NVDEC session briefly.

A source that is also on Program decodes at the larger size, and Program scales it down at
composite as it already does for multi-size cells. The cost is more decode MP/s for that source.
Program's picture does not change.

The plan reports each resize in `decode_resizes`, with the extra MP/s. Admission counts them
(§7: at most `routing.max_decode_escalations`, default 2). Until a resize lands, the source is
blitted, not identity: a 640x360 tile is letterboxed to 1080p at 14.1 ms per frame on one core. The decode-side scaler already emits tiles at the planned size, tagged like
the canvas (`TileScaler`, `crates/multiview-cli/src/pipeline.rs:17574-17580`). So once the resize lands, the tile matches the
canvas in size and colour tag, and the one-cell compose is the identity. Implementation detail: the
drive returns the tile `Arc` without drawing. This makes the common case (a 16:9 source to a 16:9
output) free of compose cost. Until the resize settles (1.5 s, `crates/multiview-cli/src/display_size.rs:41`), the compose
scales the smaller tile. A tile with a different aspect ratio is letterboxed by the compositor.

**No GPU in slice 1.** Ingest tiles are already converted to NV12 and tagged with the canvas colour
(`CanvasColor::default().output_tag()`, `crates/multiview-cli/src/pipeline.rs:14229`, applied by `TileScaler`). Generators
that cannot resize decode at the full canvas (`crates/multiview-cli/src/display_size.rs:95-100`). So a routed single source
is either:

- **the identity**, when the tile is canvas-sized at the canvas aspect ratio (generators, and any
  16:9 source once its decode follows the routed size); or
- **a letterbox or pillarbox with a pure-integer CPU blit** (the ADR-0103 wall scaler,
  `crates/multiview-cli/src/monitor_wall.rs:179-229`), with colour samples copied unchanged (tag
  equal). Measured at p50 9.4 ms (720p) and 14.1 ms (1080p) per frame on one core.

Slice 1 therefore adds no second GPU compose. It does not use the CPU reference compositor either,
which is measured at 198 ms per 720p frame on one core.

The identity shortcut is taken **only** when all of these hold; otherwise the full compose runs:

- the tile and the canvas have equal width and height;
- the pixel format is NV12 on both sides. Stride does not matter: the encoder's frame converter
  repacks into libav planes (`crates/multiview-output/src/sink.rs:601,654`);
- the tile is progressive. An interlaced-flagged tile always takes the full compose;
- the tile carries no alpha plane;
- the cell has opacity 1 and no border or radius;
- the tile's full `ColorInfo` equals the canvas `ColorInfo`: primaries, transfer, matrix **and**
  range.

**What this colour rule does and does not prove.** Every ingest tile is tagged with the canvas
colour at decode (`crates/multiview-cli/src/pipeline.rs:14229`). `TileScaler` retags without converting
(`crates/multiview-cli/src/pipeline.rs:17593-17620`). So the tag comparison above always passes for an ingest tile. It does
not prove that the source's native colour matches. That retag already exists on **Program**:
Program composites the same tiles with the same tags.

So a routed source shows exactly the samples Program would show for that source in a full-canvas
cell. Invariant #8 is no worse on a routed output than on Program today. Fixing native colour
carry-through at ingest (for example a BT.601 or full-range source) is a pre-existing gap, filed
as #310. The routing path must not hide it: slice 1 tests that a routed
source and the same source on a full-canvas Program cell give byte-identical frames.

### 2.5 Preview and Clean

#### Effective sink tap matrix (issue #795)

The following matrix distinguishes implemented taps from planned routed buses. “On-air” is the baked Program path; it does not mean every raw sink receives the encoded Program picture. The existing live-preview picture slot is a pre-bake copy of the Program canvas, not a separately routed Preview bus or the M/E's PVW source. Video tick identity follows the Program tick unless a bounded latest-frame boundary drops or holds a frame. Audio is independently paced by its sample clock and can have bounded queue loss.

| Destination | Effective video tap | Key / overlay / subtitle behavior | Audio tap | Time, latency, and loss behavior |
| --- | --- | --- | --- | --- |
| Encoded Program outputs | `overlaid`, after Program composition and `baker.bake` | Program keys are already in the composed canvas; bake overlays are present. Subtitle slots follow each output's declared subtitle medium and route; they are not implied by the picture tap. | Program mix after loudness processing, unless output routing selects another supported feed | Video is offered at tick T with tick-derived PTS. Base workers use bounded offers; stalls beyond the admitted horizon fail explicitly. |
| Encoded Clean outputs | `item.canvas`, before the monitoring bake | Program composition and keys are present; monitoring bake overlays are absent. Subtitle handling is still output-slot-specific. | `follow` resolves to Program mix, post-loudness | Published for T before router tick T; a bake-consumer gap substitutes Clean's own last pre-bake frame for missed ticks. |
| Latest live-preview picture slot | Compositor `frame.canvas`, before bake | Contains the compositor's Program canvas; monitoring bake is absent. | Post-loudness Program PCM tap; bake consumer pushes when WHEP egress is wired | Latest-wins `SwapCell`; readers may skip intermediate pictures. PCM queue is bounded/drop-oldest. |
| Display picture | Same pre-bake `frame.canvas` Arc | Monitoring bake overlays are absent; it shares the Program composition and key content. | Post-loudness Program PCM via bounded drop-oldest feed when program audio exists; video-only runs use a paced silence bus | Wait-free latest-frame mailbox; display can miss frames. Audio device stalls shed queued blocks; neither sink paces the output clock. |
| NDI picture | Same pre-bake `frame.canvas` Arc, converted on the NDI sink thread | Monitoring bake overlays are absent; it shares the Program composition and key content. | No routed Program audio path is established by this tap | Wait-free newest-wins mailbox; slow SDK send cannot block the engine. |
| Routed picture outputs (including Cast) | **Current:** selected `program`, `clean`, source, or layout picture bus. **Planned:** a routed `preview` picture bus | Current Program/Clean follow the taps above; source/layout content follows its own composition. A distinct Preview bus is not implemented. Subtitle slots remain independently declared per output. | `follow` is feed-specific; explicit supported feeds can select Program, source, tracks, or none | Bus moves occur at encoded rendition boundaries; implemented aux buses hold last-good and expose degradation/fallback. Bounded queues drop rather than grow. |

This matrix describes declared behavior, not a claim of marker-based end-to-end measurement. In particular, tick/key/caption/meter marker and PCM-impulse comparisons across physical sinks, bake stalls, and reconnects remain unverified. Do not infer equal A/V phase across sinks from shared tick names: output audio and raw display audio have separate downstream queues and device clocks. No sink tap may add work to or wait on the fixed output clock.

- **The live-preview picture slot is not the routed Preview bus.** The existing slot receives
  the composited Program canvas `frame.canvas` before the monitoring bake (as in the matrix above); it is
  not a separately composed picture and does not follow the M/E's PVW selection. The switcher's PVW
  "bus" remains a raw sample of the PVW source's tile `Arc`, at tile size, for the monitor
  (`crates/multiview-engine/src/switcher_hook.rs:110-126`); nothing composes or encodes it. The distinct
  routed **Preview** bus described here is proposed, not implemented: it would be a one-cell aux canvas
  whose cell follows the M/E's PVW selection. The switcher hook already knows the selection every tick
  (`crates/multiview-engine/src/switcher_hook.rs:61`). It would publish it into a wait-free `SwapCell`,
  written only when it changes (the ADR-0104 §4 pattern). The aux thread would rebind its cell when the
  cell changes (`CompositorDrive::rebind_cell`, `crates/multiview-engine/src/drive.rs:480`). This is the
  "own admitted compositor/rendition" that `crates/multiview-engine/src/switcher_hook.rs:113-115` calls for.
- **Clean** = the Program canvas without the monitoring overlay bake (labels, tally borders, clocks,
  watermark: `BakeContext`, `crates/multiview-cli/src/pipeline.rs:5146-5195`). The bake consumer offers `item.canvas` instead
  of `overlaid` to the Clean encoder. It costs no compose, only one encoder while selected. When a DSK
  stage exists (ADR-0054), Clean is the tap before the DSK. The routing contract does not change.
- **Clean as built (slice 2, #305).** `{"bus":"clean"}` is the implemented routed picture bus; unlike the
  proposed Preview bus, it is available today and needs an M/E (`switcher-required` otherwise). The bake consumer publishes `item.canvas` (the
  Program canvas before `baker.bake`) into the Clean slot with `OutputRouter::publish_clean`, just
  before the router's tick, so the Clean encoder gets frame T in tick T. It is one `Arc` clone into
  a wait-free `SwapCell`, no copy, and a single cached-bool check when nothing selects Clean. The
  aux thread never composes Clean and never wakes for it: routing only Clean leaves the clock's aux
  gate closed and sends no aux tick. Clean is always fresh for the take gate (§4.5): it is published
  every tick by the bake consumer itself, never by the aux thread, so an aux-thread failure never
  moves an output off Clean (only aux-composed buses fall back on that path). A Clean output still
  degrades and falls back (§4.4) when its OWN live encoder refuses frames (a full worker queue,
  counted per key) — a starved encoder, not a stale feed. A bake-consumer stall
  that sheds hot-queue ticks substitutes Clean with its own last pre-bake frame
  (`OutputRouter::substitute_clean`), exactly like Program's base-worker substitution, so a consumer
  gap alone never fails the Clean key either. `audio = follow` on Clean is the program mix.

---

## 3. In, around, through: layouts and buses inside each other (#243)

**Layout-as-a-source.** An active layout aux canvas publishes each composed frame `Arc` into a
`TileStore` with the reserved id `layout:<id>`, stamped at the exact PTS for `T+1`. That store goes into the catalogue
store map, so:

- the M/E's PVW and PGM can select `layout:NewsOne` like any source (ADR-0104 admission:
  `validate_source_configured` accepts stored layout ids as `layout:<id>`);
- the fresh-frame take gate works unchanged (`state_at(...).is_live()` on that store);
- the AUTO dissolve works unchanged (it is a full-canvas tile, `crates/multiview-engine/src/drive.rs:252`).

**Latency.** The layout composed from inputs at tick T is stamped for the exact PTS of tick T+1. Program at tick T therefore keeps the prior layout; Program at T+1 latches the new one (nearest-not-after, `crates/multiview-framestore/src/tile.rs:592`). This preserves the one-tick delay even when aux completes before Program reads its stores. The stamp comes from `OutputClock::pts_at(T+1)`, not a rounded period.

Under load the aux thread can lag, and Program then latches an older layout frame. The **actual**
age is known per tick: `CompositedFrame::source_times` gives the stamp of the selected picture
(`crates/multiview-engine/src/drive.rs:71-73`). The audio delay follows that actual age (§5.4). A layout frame older than 4
ticks ages through the store's normal freshness ladder (`crates/multiview-framestore/src/tile.rs:521-530`), so the take gate and the
STALE handling apply to it like any other source.

The alternative is to compose the layout on the clock before Program. That puts an N-cell composite
on the clock task, which ADR-0103 rejected ("A second compositor pass on the clock thread … risks
invariant #1"). One tick of latency is the price of keeping the clock clean, and it matches what a
hardware multiviewer feeding a switcher input costs.

**Buses inside layouts.** A layout cell may bind `bus:program` or `bus:preview`, the classic
multiviewer with PGM/PVW tiles. The bake consumer publishes the composited Program canvas into
`TileStore` `bus:program`. That costs one `Arc` clone per tick, because the canvas `Arc` already
exists at `crates/multiview-cli/src/pipeline.rs:4764`. The Preview aux canvas publishes into `bus:preview`. Both are one tick
behind.

**Cycles are refused.** One example: Program shows `layout:A`, and A contains `bus:program`. Every
plan computes the feed graph. An edge goes from each feed to the feeds its cells bind, through the
M/E's current PGM/PVW selection. A take or a layout edit that closes a cycle gets 422 `feed-cycle`
with the path. The engine re-checks at adoption, because the M/E selection can change between plan
and tick. A cycle found at the tick refuses the take (typed outcome) and keeps the last-good feed.

**The first-slice restriction is removed.** `first_slice_me_layout_supported` (`crates/multiview-cli/src/pipeline.rs:281`)
existed because the Program canvas *was* the multiview, so a switcher would have replaced it. In the
new model, with `[switcher]` declared, the Program canvas is the M/E bus: a one-cell canvas, exactly
as today. The document's configured multi-cell layout is admitted as the stored layout `config`,
routable like any other. Startup no longer fails, and nothing is "replaced". Existing configs keep
working. The configs that fail today (switcher plus multi-cell) start, with Program = the M/E. By
default their outputs carry Program, and the operator routes `layout:config` to the outputs that
should keep the wall.

*As built (#307 PR 1).* One pure function, `MultiviewConfig::program_canvas`
(`crates/multiview-config/src/admission.rs`), derives the Program canvas for `Pipeline::build`, the
control plane's start-up admission (`boot_model::admit_for_boot`, every `desired.json` commit, the
config watcher) and the engine command drain. A document that already is one unstyled, full-canvas,
opaque cell bound to `program_source` is used unchanged (same cell id, byte-identical first-slice
behaviour). Any other document gets a synthesized cell: x = y = 0, w = h = 1, z 0, `fill`, opacity 1,
bound to `program_source`, on the same canvas, with the reserved id `me1.program` (lengthened with
`~` if an authored cell already carries it). Overlays with a switcher are still refused. Deviations:
the configured layout's library id is its seeded working-layout id (`schema_v1`, from
`state.rs` `seed_working_layout`), not literally `config`; it is routed with
`POST /routing/output/take` `{"layout":"schema_v1"}`. With a switcher, the drain keys the Program
drive by the M/E's cell alone; a stored layout from the config watcher (an accepted edit) updates
only the document mirror, never the Program drive, and never resets the M/E's Program binding.

**Cell edits are refused under a switcher (#307 review M1).** `POST /commands/swap`, a video→cell
`POST /routing/video/take`, and a salvo take/fire (`POST /salvos/{id}/take`, `/fire`) whose salvo
recalls a layout or cell sources would change neither Program (the M/E bus) nor the stored layout
outputs consume, so they would be silent no-ops. With a switcher M/E declared in the accepted
config they answer 422 `switcher-owns-program`, after the route's role and per-object
authorization (no existence leak) and before the idempotency reservation (no key burned, nothing
sent). The detail says Program is the M/E bus and names what to use instead: edit the stored layout
with `PUT /api/v1/layouts/{id}` (routed outputs showing it update live) or a switcher select
(`POST /switcher/commands/select_preview` / `select_program`). Audio/subtitle takes, salvo arm and
cancel, and a salvo of only tally/UMD recalls are unaffected. The drain keeps a backstop: such a
command that still reaches it (for example from event automation) is dropped with one warning per
drain (debug afterwards) and does **not** touch the working-config mirror, so the mirror never
diverges from the accepted state. Without a switcher every route behaves as before. Tally and audio-follow-video read the one bound Program
source as before; removing the source on Program still slates the Program cell (fail-closed).

*As built (#307 PR 2): a stored layout as an M/E source.* Scope: `layout:<id>` on PVW/PGM and on
numbered mixer inputs, taken with CUT/AUTO/DIP through the unchanged engine path. Not in this PR:
`bus:program`/`bus:preview` cells and the feed-cycle check (PR 3), audio-follow-video for a layout
source (PR 4) and the UI (PR 5).

- **API.** `select_preview`/`select_program` take exactly one of `source`/`input`/`layout`
  (`source: "layout:<id>"` is the same request); `layout` on `cut`/`auto` and `output` stay 422.
  `POST /patch/take` takes a mixer crosspoint `{"layout": id}` (engine source `layout:<id>`); each
  distinct stored layout is read once per request (at most 4, as for sets, #308); `{"bus": …}`
  on a mixer input stays 422 `unknown-source`. A mixer `{"layout"}` crosspoint inside an atomic
  multi-destination set (mixer + output) is refused 422 `unknown-source`: its registry
  ensure/fence/adoption wait and revision guard run on the single-destination mixer take only. With numbered inputs a layout select must name a layout already patched to an
  input (`not-on-an-input`), exactly like a source. A layout patched to an input is not written
  to `desired.json` (it is a runtime registration; the input keeps its configured source there).
- **Admission.** The routing rule of `resolve_layout` (exists, parses, solves, running-canvas gate,
  every cell opaque) plus: no cell binds `layout:*` or `bus:*` (422 `layout-not-admissible`,
  "nested layouts and buses are not M/E sources"). An unknown layout is 422 `unknown-source`.
- **Authorization (§6.3).** A layout select or patch needs Read on the layout AND on every source
  its stored body binds (one generic 403, before any 422 detail, before the Idempotency-Key). A
  CUT/AUTO (plan and submit) whose current Preview is `layout:X` needs the closure of X's
  REGISTERED body (what the engine composes; not registered = 409 `layout-changed`). A select of
  an input patched to `layout:X` needs it too. A plan registers nothing.
- **Execution-bound authorization (review A1).** Authorization is checked against a snapshot, but
  commands queue: a select or re-patch queued before a CUT, or a body edit, could otherwise put an
  unauthorized source on air. Every CUT/AUTO and select carries a `SelectionGuard`
  (`switcher_control.rs`): the resolved Preview a CUT/AUTO authorized, the resolved source a select
  authorized (`in:N` through the table), and — when that source is `layout:*` — the authorized
  body revision. At the tick (and again when a held take is replayed) the driver refuses a command
  whose guard no longer holds with `selection-changed: the Preview or input changed after this
  operation was authorized; re-plan`; nothing changes. The driver learns body revisions at adoption
  (`LayoutSourceSet` entries carry them; ≤ 4, no per-tick allocation). An unguarded command
  (`expect: None`) behaves as before.
- **Patch execution guard (review A4).** A patch names a layout id, not immutable content, so a
  body edit after `ensure` could otherwise put an unauthorized body on an input (and on Program
  with `on_air: allow`). `take_patch` keeps the revision `ensure` returns for each layout member and
  sends `SelectionGuard.member_revisions` (`[(layout:<id>, revision)]`). The driver refuses the
  whole patch `selection-changed` (no member applied) when the revision it holds for any listed key
  differs — at the first drain and again when a held patch is replayed after prime. An armed salvo
  half (`PatchArmed`, #308) carries no guard (the control never sends one; salvo members are not
  layout sources) and is exempt.
- **Registry.** `MeLayoutRegistry` (control, one std mutex, never touched by the clock) holds at
  most **4** layouts (409 `capacity` for a fifth; the key is released), one demand lease per
  bound source (label `switcher:me1:layout:<id>`; a select of a layout takes no per-select
  source lease), and the instant the M/E last referenced each. A sweep every second drops an
  entry not referenced by the M/E (Program, Preview or a patched input, from the engine snapshot
  and readback) for **10 s** (`ME_LAYOUT_LINGER`). Every mutation that touches the engine
  adapter (`ensure`, `update_body`, `remove`, `sweep`) calls it while still holding the registry
  mutex (lock order registry → adapter writer; the adapter never calls back), so a removal can
  never unregister a concurrent fresh registration of the same id (review A2); a removed entry's
  leases are released after its unregister.
- **Lifecycle fence (review A3).** The registry keeps a per-layout fence (bounded at 1024; the
  smallest is evicted and raises a floor every unfenced id uses). An edit or delete holds the fence
  at "committing" (every registration refused) across its repository commit and completes it with
  `next_layout_revision()` taken after the commit. `ensure` (first registration, re-registration
  and re-select refresh) refuses a body whose revision is at or below the fence with 409
  `layout-changed` ("the layout changed while this request was in flight; retry"); the
  Idempotency-Key is released. So a request that read the body before an edit or delete can never
  register the old or deleted body.
- **One store per body revision (review r2).** The binary's adapter (`multiview-cli`
  `me_layouts.rs`) creates a NEW `layout:<id>` `TileStore` for every registration AND every body
  change, so every frame a store holds was composed from exactly one body. Order: (1) publish the
  compose set with the new body and new store (the aux starts filling it; the old store is no
  longer fed and holds last-good of the old, already-authorized body); (2) off the clock, wait up
  to 1 s (`PRIME_WAIT`) for the new store to be `is_primed()`; (3) publish the engine set with the
  new store AND the new revision as one entry — the hook swaps both in one adoption and rebinds
  the Program cell to the new store on that tick (no NoSignal tick when it primed). Until (3) the
  clock holds the old store with the old revision; from (3) the new pair. So the engine never
  holds a revision for a store that holds another body's frames, and a revision guard binds the
  pixels too. The wait (2) runs on a short-lived promoter thread (`me-layout-prime`, one at a
  time, 2 ms poll, exits when nothing is pending): the caller is the registry, holding its std
  mutex inside an async handler on a tokio worker, so it must not sleep. While a body is pending
  the adapter reports not-adopted, so the control's existing ≤ 1 s acknowledgement wait covers
  prime and adoption (a slower prime answers 503 `engine-busy`, key released; a retry succeeds
  once promoted). **Never primes:** if the store has no frame after 1 s (aux wedged or failed) the
  engine set is published anyway; that store ages to slate exactly like an aux failure. A CUT or
  select guarded by a just-edited revision before its promotion is refused `selection-changed`
  (fail closed, re-plan). A routed Preview monitor (below) reads the compose set's store, so it
  can show the committed new body up to one prime earlier than Program; it has no execution
  authority.
- **Engine adoption.** The adapter publishes the compose set to the routing-aux thread first,
  then a `LayoutSourceSet` (`LayoutSources`: `SwapCell` + generation `AtomicU64`). The frame
  hook does one Acquire load per fresh tick, after the legacy control and before `drain_at_tick`;
  only on a generation change does it insert/replace the `layout:*` stores in the drive, the
  driver's primed stores and the preview stores (allocation only then) and acknowledge the
  generation. Acquisition is **bounded** (review I1): one `SwapCell::try_load` attempt; if a
  publish raced it the hook keeps its previous set, neither records nor acknowledges the
  generation, and retries next tick. The deferred-removal path reads the hook's cached copy of the
  last adopted set, never reloading on the clock. A removal of a key the M/E still references (PGM, PVW, a patched input, or the held
  take) is deferred and re-checked every tick (O(≤4), no allocation) until released. Repeat ticks
  do not adopt. A select/patch naming a newly registered layout waits (≤ 1 s, off the clock) for
  that acknowledgement before it is enqueued, so the drain that sees the command has the store;
  otherwise 503 `engine-busy`, key released.
- **Compose.** The routing-aux thread composes each registered layout after the routed feeds with
  its own `LayoutCanvas` (rebuilt when the body `Arc` changes; each body has its own store) and `publish_arc(frame, OutputClock::pts_at(T + 1))`
  into the `layout:<id>` store. The clock offers ticks while a routed feed **or** an M/E layout is
  active (second gate flag, `AuxTickSender::me_layout_flag`, owned by the registry). The halved-
  cadence back-off applies unchanged. Latency is one tick, as above.
- **Overlay bake (overlay builds).** An M/E layout source carries the same per-cell overlay bake as
  a routed layout (its own layers: labels, meters, flags, tally, clock, safe area): the composed
  picture joins the tick's parallel bakes and the baked frame is published into its store at
  `T.pts` (a failed bake publishes the clean picture; every layer off publishes the clean compose
  at once). Per-cell chrome is inside the picture; Program's own chrome draws over it. Its bound
  sources join `wanted_sources`, together with every registered `layout:<id>` key while anything
  bakes; the cap is `(8 routed + 4 M/E bakes) × 64 cells + 4 keys`, deduplicated before
  truncation. The bake consumer publishes signals while the M/E layout flag ticks the aux thread.
  **Tally:** in every aux bake (routed layouts too) a source is red when Program names it or an
  M/E layout whose body binds it, and green likewise for the PVW selection. The per-key bound
  sources are precomputed when the M/E set changes, so the lookup allocates nothing per tick.
- **Routed Preview of a layout (review M2).** The routing-aux store lookup falls back to the M/E
  layout compose set (`routing_aux::with_me_layouts`: one `SwapCell` load, linear find over ≤ 4,
  only for an unknown `layout:*` id), so a routed Preview feed — and any routed `src:` lookup —
  publishes the composed layout while Preview is `layout:<id>`.
- **Failure.** If the aux thread panics or wedges, the layout stores are simply no longer fed and
  age LIVE → STALE → NO_SIGNAL (slate) on Program; the clock never waits
  (`crates/multiview-engine/tests/switcher_layout_source_chaos.rs`).
- **Edit/delete.** Editing a registered layout needs `program:main` scope, the `me1` object and
  Read on every source of the NEW body (403 `routed-layout`); the new body must stay admissible
  (422 `layout-not-admissible`, checked before the commit). After the commit the body swaps at the
  next tick (revision taken after the commit, like `notify_layout_change`). Deleting a layout that
  is registered as an M/E source **at all** — on Program, Preview or an input, or merely lingering
  — is 409 `layout-on-air` ("take it off Program, Preview and every mixer input, then retry after
  10 s") and nothing changes; an unregistered one is fenced, then deleted.
- **Audio.** A layout on the M/E's Program is **silent** on the Program audio bus until PR 4:
  `audio.rs` `select_program_source` finds no channel named `layout:<id>`.

**`apply-layout` in the new model.** It means "route layout X to the feed `program`'s canvas".

- **No switcher declared.** It keeps today's meaning exactly: the Program canvas swaps to X at the
  next boundary (`crates/multiview-control/src/routes/mod.rs:756-942`, unchanged).
- **Switcher declared.** The Program canvas is the M/E bus, and replacing it would break the bus
  (`crates/multiview-engine/src/switcher_hook.rs:66` rebinds a named cell that a foreign layout does not have). The call answers
  422 `switcher-owns-program`. The detail names the two operations that do what the operator means:
  `POST /routing/output/take` (layout to an output) and `POST /switcher/commands/select_preview`
  with `layout:<id>`. It never silently changes something else. *As built (#307 PR 1):* the check
  runs before the idempotency reservation (nothing reserved, persisted or sent). Since #307 PR 2
  the detail names the real M/E-source operation: `select_preview` with `{"layout": id}` (or a
  mixer patch `{"layout": id}`), then CUT or AUTO. The
  old `layout-not-admissible-with-switcher` problem is no longer returned by apply-layout; its
  slug remains only for the overlays refusal on persisting commands.
- An optional body field `target: {output: id}` makes `apply-layout` a thin alias for an output
  take, so the Layouts page "Apply" can offer "Apply to output …". *As built:* it calls the take's
  own handler body (`take_output_as`), so authorization (Write and output scope on the output,
  Read on the layout and its whole source closure), the Idempotency-Key contract, limits and the
  response are the output take's. It works with or without a switcher.

---

## 4. Switching an output's video feed live

### 4.1 Decision: a take moves the output's subscription between encoded buses

A take moves the output's subscription between two encoded buses. Both encoders stamp PTS/DTS
from the same Program tick counter (`crates/multiview-cli/src/pipeline.rs:6518`; the encoder accepts only the next tick,
`crates/multiview-output/src/sink.rs:646-655`). So the move needs no restamp, and no RT-13
splicer. What it needs is a keyframe on the destination at the move tick and identical parameter
sets, and §4.6 proves both.

The output's sink never restarts. Its muxer keeps its streams and continuity counters; only the
source of its packets changes, at a window boundary of the dispatcher.

This replaces round 1's "a take never opens an encoder or moves a muxer binding". Moving the
binding *is* the route. What stays is the safety intent: nothing in a take runs on the clock, and
nothing in a take blocks the bake consumer (§4.4).

### 4.2 The cut

Tick T is the move tick (§4.5).

1. **Destination ready.**
   - If the encoded bus for `(new picture bus, the output's settings)` exists, the move waits for
     that bus's next IDR. It forces one only within the **per-encoded-bus force floor**:
     - at most one forced IDR per 2 s per encoded bus, for takes and the ADR-0049 viewer-join/PLI
       force path together (`crates/multiview-ffmpeg/src/encode.rs:208-216`), through one per-bus
       gate. There is one floor, not two: the caller-owned 2 s floor already governs that seam;
     - when the floor is not met, the move happens at the next natural or already-due IDR, at most
       one GOP later (2 s on mda001).

     So no principal can make another principal's output carry more than one extra IDR per 2 s.
   - If it does not exist, the engine opens it **off the clock** (§4.3). It starts at an absolute
     tick T0 (§4.3) and moves the output at T = T0 + 1 or later, at a forced IDR. The spike moved
     at T0 + 10.
2. **Keyframe with parameter sets (the move gate).** Each encoder is opened with `forced-idr=1`, so a forced I picture is a true IDR.
   `VideoRenditionEncoder` lacks the option today (`crates/multiview-output/src/sink.rs:578-595`), and it lacks a method that
   forwards to `VideoEncoder::force_next_keyframe` (`crates/multiview-ffmpeg/src/encode.rs:208-216`).
   Slice 1 adds both. The move happens only when the destination packet stamped T is a decoder-ready
   RAP (`StreamCodecParameters::is_decoder_ready_rap`, `crates/multiview-ffmpeg/src/packet.rs:384`).
   `is_decoder_ready_rap` is necessary, not sufficient: it is true on an IDR NAL alone. The gate
   also parses the access unit and requires its parameter sets in it: SPS and PPS for H.264,
   VPS, SPS and PPS for HEVC. They are there because no family is opened with
   `AV_CODEC_FLAG_GLOBAL_HEADER`, and libavcodec then sets NVENC `repeatSPSPPS`, x264
   `b_repeat_headers` and x265 `repeat-headers`. VAAPI and VideoToolbox outputs are not routable
   in slice 1 (`output-kind-unroutable`) until the same check exists for them.
   Otherwise the move is retried at the next tick, up to 3, then refused with `encoder-not-ready`
   while the output keeps its feed.
3. **Timestamps.** The output's packets are window T−1 from the old encoder, then window T from the
   new one. PTS = DTS = tick index in 1/cadence on both, so the step stays one tick. B-frames are
   off (`crates/multiview-output/src/sink.rs:582,589`).
4. **Parameter sets.** Encoders that share settings (and the same libav encoder) produce
   byte-identical SPS/PPS (VPS for HEVC). §4.6 measured this for libx264 and libx265, with one
   encoder opened 200 ticks late. They carry them in band at every IDR, because the crate never
   sets `AV_CODEC_FLAG_GLOBAL_HEADER` (`crates/multiview-ffmpeg/src/encode_options.rs:24-28`).
   So the output's muxer init (TS PMT, fMP4 `EXT-X-MAP`, FLV sequence header, MoQ catalog
   description) usually stays valid. **Identity is not assumed.** The engine compares the new
   encoder's in-band parameter sets with the moving output's current ones at the move:
   - **equal**: a plain move;
   - **different** (same codec, size and format): still correct for consumers that read in-band
     sets: MPEG-TS (HLS TS segments and SRT: the decoder re-reads SPS/PPS at the IDR, and the
     segmenter starts a segment there), FLV and MoQ (a new group starting at the IDR with its
     sets). Slice 1 routes those. For consumers with out-of-band init (fMP4/CMAF `EXT-X-MAP`, a
     MoQ catalog description, an FLV sequence header) a difference is signalled as a
     discontinuity on that output (`EXT-X-DISCONTINUITY`, a new init), and the event says "a brief
     decoder reset on this output"; it is never spliced silently;
   - a change of codec, size or pixel format is impossible by construction (the key includes the
     output's settings) and is an internal fault `encoder-format-mismatch`.

   **Slice 1 behaviour (no mux re-init is built).** Each dispatcher binding carries
   `inband_parameter_changes_ok`, set by the pipeline from the output's container: `true` for
   MPEG-TS muxers only (HLS TS segments, SRT and RIST push, a `.ts`/`.m2ts`/`.mts` file, the
   internal `program.ts` anchor); `false` for LL-HLS (fMP4/CMAF), RTMP/FLV, WebRTC/WHIP, MP4/MKV
   and other files, and the raw-frame sinks (NDI, AES67, where it does not apply). With `true`, a
   move or fallback onto a RAP whose parameter sets differ (or whose scan was rejected as
   malformed) splices at that RAP, which carries the new sets in band, so an MPEG-TS decoder
   reconfigures there. The dispatcher also bumps the output queue's generation (it does not arm the
   RAP gate or flush the backlog); in slice 1 no MPEG-TS muxer reads that generation, so no
   `EXT-X-DISCONTINUITY` and no continuity-counter reset is written, and the MoQ publisher treats
   the bump as one dropped window and resumes at the next RAP. With `false`, a take's move is
   **refused** (`Refused(FormatMismatch)`: "This feed's encoder settings differ from the output's;
   the take was refused to avoid a corrupt stream") and the output keeps its feed. A fallback cannot
   be refused (the routed feed is gone), so on such an output it splices at the RAP with the same
   generation bump; that output's out-of-band init is then stale until restart (the operator sees
   the fallback event). Equal sets always move. Writing a real discontinuity (HLS tag, TS continuity,
   new fMP4/FLV init) is owed by a later slice.

   **Slice 2:** HLS (TS segments) writes `EXT-X-DISCONTINUITY` before the segment that starts at
   the changed-set RAP. The queue marks the first window admitted after the
   `DecoderConfigChanged` discontinuity (`BatchLease::decoder_config_changed`); the HLS packet
   source reports it once at that window's keyframe, and the segmenter marks the segment starting
   there in the main playlist and every rendition playlist. A loss never sets it. SRT, RIST and
   `.ts` files still carry the new sets in band with no other change.

   Which case NVENC gives across a live open is measured on mda001 (slice 1 acceptance).
5. **Format.** An output's format (size, cadence, pixel format, colour tags, codec settings) never
   changes on a take, because the destination key includes the output's own settings. A format
   change is RT-15's migration, a separate operation.
6. **Lagging feeds.** A picture bus whose aux frame for tick T has not arrived is held: its encoder
   is fed the newest frame with that frame's own generation label. A live encoder that refuses
   the offered frame (a full worker queue) is counted per key, not per bus (§4.4): Clean included,
   whose picture is otherwise published fresh every tick, its outputs degrade at 60 refused offers
   and fall back at 150. After 60 held ticks the alarm
   `routing.degraded` is raised. After 150 held ticks (5 s), whether the aux thread is dead or
   wedged, every output subscribed to that bus moves to
   Program at an IDR, with the typed event `fallback:aux-failed`. An output is never frozen
   forever. The bake consumer's own substitution path (`crates/multiview-cli/src/pipeline.rs:7173-7195`)
   becomes per picture bus, so a consumer stall never feeds Program pixels into another bus's
   encoder.

What each consumer is expected to see at the move. The design relies on the facts below. Each is
verified per protocol in the slice that ships it (§9). §4.6 proved the MPEG-TS rows.

| Output | Sees |
| --- | --- |
| HLS (TS segments) | The packet-fed segmenter rotates on a video keyframe (`crates/multiview-output/src/sink.rs:2693-2715`), so a new segment starts at the moved IDR. Media sequence continuous, no `EXT-X-DISCONTINUITY` (identical SPS/PPS, continuous PTS) |
| LL-HLS / CMAF | A new part/segment at the IDR; the init segment is unchanged because the parameter sets are identical |
| SRT / RIST (MPEG-TS) | One muxer, so continuous PCR, continuity counters and PTS; an IDR with in-band SPS/PPS |
| RTMP / FLV | Continuous timestamps, a keyframe tag, no new sequence header (identical SPS/PPS) |
| WebRTC (WHEP output, WHIP push) | Continuous RTP timestamps; the IDR arrives, so no PLI round trip |
| MoQ | A new group at the IDR; the catalog description is unchanged |
| NDI, display (KMS) | No encoder: the output subscribes to the picture bus directly and switches at frame T |

### 4.3 Encoders: opened live, off the clock, keyed by (picture bus, settings)

- **Registry.** The control side keeps an encoder registry: key `(picture bus, settings)` to
  `{encoder worker, subscribers, linger deadline}`. It extends today's start-time keying by settings
  (`crates/multiview-cli/src/pipeline.rs:2830-2842`) with the picture bus. Absent config gives today's keys (`program`,
  settings), today's encoder count and today's pixels.
- **Opening is admitted and serialised.** Admission **reserves** the encoder session at plan
  acceptance, before the open, so two takes on adjacent ticks cannot both pass against the same
  NVML count. At most one live encoder open runs at a time per GPU; others queue, bounded at 4 and
  refused beyond that. A failed open releases the reservation and refuses the take with
  `encoder-not-ready`.
- **Opening is off the clock and off the consumer.** A take whose destination does not exist spawns
  a `RenditionWorker` on a new OS thread (the existing worker type, `crates/multiview-cli/src/pipeline.rs:6964-6984`). The
  encoder opens there; an NVENC open can take hundreds of ms.
  - **Open deadline.** 90 ticks (3 s at 30000/1001) from admission to the destination's first
    completed window that passes the move gate (§4.2 step 2). On overrun the take is refused
    `encoder-not-ready`, the session reservation is released, the worker is handed to the reaper,
    and the output keeps its previous feed. The operator sees "The encoder for this feed did not
    start in time".
  - `VideoRenditionEncoder` today always starts at tick 0 and rejects anything else
    (`crates/multiview-output/src/sink.rs:604,646-655`). Slice 1 adds `starting_at(T0)`: the first frame it accepts is T0, and
    that frame is an IDR.
  - T0 is the tick after the open completes.
  - The bake consumer offers frames to a new worker with `try_send` (drop when full), never with the
    bounded wait it uses for established workers (`offer_within`, `crates/multiview-cli/src/pipeline.rs:7193-7206`). So a
    slow open or a warming encoder cannot hold the consumer.
- **Rebinding.** The dispatcher's bindings are fixed for one generation today
  (`crates/multiview-cli/src/rendition_dispatch.rs:61-79`). Slice 1 adds two contracts, because
  video and audio move at different boundaries (§5.2):
  - `rebind_video(output, key, at_tick)`: windows before `at_tick` carry the old key's video, and
    windows from `at_tick` the new key's;
  - `rebind_audio(output, key, at_sample)`: audio packets that start before grid boundary G carry
    the old key, packets from G the new key. `key = None` is the shared program stage: slice 2
    uses it to return an output from its private bus (§5.2). An audio-only take's move is
    unconditional; a video take's audio move follows its video move and is dropped with it.

  Each swap is atomic per output at its own boundary.
- **Window closure with a live-opened stage (the rule that protects Program).** The dispatcher
  closes a window on the **base** stages only: the base (startup) video stages and the audio
  stages must be complete up to its end (`RenditionDispatcher::drain_base` in
  `crates/multiview-cli/src/rendition_dispatch.rs`). A stage opened live **never gates a base
  window**, not before its first completed window and not after it: its windows are not delivered
  to anyone until an output moves onto it, and a slow, wedged or failed live stage can delay no
  window of any other stage. This is stronger isolation than "every live stage is complete": the
  live stage's watchdog (`fail_stale_dynamic`) and per-binding admission fail it alone, and its
  subscribers fall back to Program. An output is rebound only to a window the destination stage has completed and whose first video
  packet passes the move gate (§4.2 step 2). Two tests pin this, and they fail without the rule: a
  live open whose encoder is slow (several ticks) or wedged (never produces) leaves every existing
  output's windows closing on time with none late or missing; and the moved output's first packet
  after the move is a keyframe carrying its parameter sets. The open-storm and wedged-live-open
  chaos tests (§9) assert the same.
- **Gaps on a live-opened worker.** The consumer `try_send`s to a new worker and may drop a tick.
  The worker fills the missing tick with its last frame, so its encoder still sees consecutive
  ticks (`crates/multiview-output/src/sink.rs:646-655`) and its windows stay contiguous.
  `migration::OutputCrosspoint` / `PacketRouter::move_sink` (`crates/multiview-engine/src/migration.rs:145-235`)
  are the same idea over the unused fan-out carrier; production uses the dispatcher, so the
  dispatcher is extended and the carrier work (#144, #154-#156) stays separate.
- **Dispatcher topology is extended before the first frame.** Today the dispatcher's encoder set is
  fixed for a run. An event from an unknown encoder key is `InvalidEvent`, which fails the
  dispatcher and aborts delivery for **every** output, Program included
  (`crates/multiview-cli/src/rendition_dispatch.rs:145,188,319-344`). Slice 1 therefore:
  - registers a new key (`add_video_key`/`add_audio_key`, with its time base, which must equal the
    cadence exactly as `RenditionDispatcher::new` requires,
    `crates/multiview-cli/src/rendition_dispatch.rs:269-272`; a mismatch refuses the open) in the
    dispatcher
    **before** the worker's first offer. The add arrives as a control event on the same consumer
    thread, so it is ordered before any packet of that key;
  - makes a packet window from a registered key that has no bound output **dropped and counted**,
    never an error;
  - keeps `InvalidEvent` for genuinely malformed events only. A unit test proves that an unknown or
    late key never aborts Program delivery.
- **Linger and close.** An encoded bus whose last subscriber left closes after 10 s. The consumer
  only **marks** it for close. The EOF, flush (an NVENC flush can take a GOP) and join run on a
  separate `routing-reaper` thread, never on the consumer or the clock. The worker's event send to
  the consumer is `try_send` while it is being closed: a full channel drops tail packets, which no
  subscriber needs. A §9 chaos test asserts that a close never moves the consumer's tick. A re-take within 10 s reuses it (+0 encoders).
  - Every live and lingering bus is attributed to the principal whose take last subscribed an output
    to it.
  - A principal may hold at most **one** lingering bus besides its current subscriptions, and at
    most `routing.max_encoders_per_principal` (default 2) routed buses in total. Its oldest linger
    closes first.
  - A re-take does not refresh the linger of a bus the principal has already left.
  - Under admission pressure, 0-subscriber lingers close before any take is refused.

  So round-robin takes cannot pin the encoder pool.
- **Merging.** Two outputs that reach the same picture bus with the same settings are on the same
  encoded bus **by construction**: the key is the same, so there is nothing to merge and nothing to
  split.
- **Phases.** ADR-R010's make-before-break phases map onto this: VALIDATE is plan and admission;
  SPIN-UP is the open; WARM is encoding from T0; SWAP is the rebind at an IDR; DRAIN+STOP is linger
  and close. What it does not need from RT-15 / #146: a second Program, a format change, a container
  discontinuity, or a restamp.

### 4.4 Isolation of the data path

- **Clock to aux:** one `try_send(Tick)` (capacity 4). A full channel drops the tick: the clock
  never waits for the aux thread.
- **Aux to picture buses:** each composed frame is published, tagged with its tick and generation,
  into its picture bus's bounded slot (latest few, drop-oldest). The bake consumer reads it without
  waiting (§4.2 step 6).
- **Encoder open:** on its own OS thread (§4.3); the consumer only `try_send`s to a new worker.
- **Aux thread** reads only `TileStore::read_at` (lock-free, `crates/multiview-framestore/src/tile.rs:592`) and the selection
  `SwapCell`s. It takes no lock the clock holds.
- **Take admission:** `try_send` into a bounded mailbox (64, the `COMMAND_CAPACITY` pattern of
  `crates/multiview-engine/src/switcher_control.rs:53`). A full mailbox answers 503 `engine-busy`.
- **A wedged or panicking aux thread** affects only the outputs on aux picture buses. They hold their last-good
  frame: `routing.degraded` at 60 ticks, then a fallback to Program with a forced IDR
  (`fallback:aux-failed`) at 150 ticks. A drop guard publishes `routing.feed_state = failed` and an alarm.
  Program and every default output continue, which is the ADR-0103 wall pattern.
- **A wedged encoder** costs only the outputs subscribed to its encoded bus. The dispatcher already isolates bindings
  (`crates/multiview-cli/src/rendition_dispatch.rs:1-5`). Starvation is counted per encoder
  key, not per bus: each refused offer to a key's worker counts, an accepted one resets it, so a healthy sibling key on
  the same bus never hides a starved one. At 60 refused offers in a row the key's outputs show `degraded`; at 150 the
  key is closed and its outputs fall back to Program (`fallback:encoder-failed`), Clean included. A consumer stall
  substitutes a Clean key's own last frame for the missing ticks and stops at the first refused offer; the key's
  `GapFill` (bound 24 ticks: a full 8-tick substitution gap on top of a full 4-deep queue) closes the rest.

### 4.5 Take gating

A take names an output and a feed. **The take state machine runs on the bake consumer**, which
handles every Program tick (`crates/multiview-cli/src/pipeline.rs:7110`), **not on the aux thread**. So a wedged aux thread
cannot stop a take from completing, being refused, or raising an alarm. At each tick the consumer:

- drains the take mailbox, where the latest take per output wins and a replaced pending take gets
  the outcome `superseded`;
- tells the aux thread which canvases to keep active, through a `SwapCell`;
- applies the gate below, using only wait-free reads: `state_at` on the stores, and each picture
  bus's newest aux frame and its stamp;
- counts held ticks per picture bus. This is also how it detects an aux thread that is dead or wedged:
  no new aux frame for N ticks.

The gate:

| Feed | Ready when |
| --- | --- |
| Source / VT / generator | `store.state_at(T.pts).is_live()`: the compositor's own freshness rule, ADR-0104 §2 |
| Preview | the PVW source passes the source rule |
| Layout | the canvas exists (each cell holds or slates on its own), **and** for a layout not active yet, at least one composed frame exists |
| Program, Clean | always |

A routed picture must also be on time at the gate: of the last tick (at the halved cadence, of the last
two). An aux thread that needs more than one tick per pass publishes late pictures. Such a feed is late, not
absent: a picture up to 15 ticks old (`TAKE_FRESH_LAG_TICKS`) counts too, if it is of a tick since the take
began (#745). The last picture of a thread that stopped never counts. Preview takes only pictures on time.

If the feed is not ready, the take is held, and the output keeps its current feed. A take still not
ready after `TAKE_PRIME_DEADLINE_TICKS` (50) is refused with `feed-not-fresh`. The output never shows
a stale, held or slate picture from a feed that was not ready, and never black. A take to an
on-demand source takes the demand lease (video and audio) on the control side before enqueueing. So
the source starts while the take waits, as `select_preview` does today (ADR-0104 §2).

### 4.6 Spike evidence

The spike ran in scratch and is deleted (§10). It used:

- the real `EngineRuntime` with `RealtimePacer` at 30000/1001 for 900 ticks;
- a Program one-cell 1280x720 canvas encoded with libx264;
- an off-clock aux thread driven by one `try_send(Tick)` from `before_compose` (since #1156, §2.2);
- from the **same** six `TileStore`s: a 6-cell layout canvas and a one-cell source canvas, each into
  its own libx264;
- output B taking b, then dead (never publishes), then c, then the layout, then d, under a flood of
  about 20,000 takes at 2,000 per second.

Results:

- **Routed output B:** 893-900 packets, every PTS step exactly 3003 (90 kHz), DTS = PTS (ffprobe).
  The forced IDRs sat exactly on the cut ticks; for example cuts at 67, 256, 364 and 457 gave
  keyframes at 67, 256, 364 and 457, besides the GOP-60 cadence.
- **Untouched output C** kept a pure GOP-60 keyframe cadence through all of B's cuts: other outputs
  are not disturbed.
- **The take to `dead`** was refused at the 50-tick deadline, and B stayed on b.
- **Program:** 900/900 ticks and 0 repeats in both arms. Program tick lateness with the aux thread
  limited to 4 cores was:

  | Arm | p99 | max |
  | --- | --- | --- |
  | Baseline | 13.6-15.6 ms | 18-19 ms |
  | With routing | 18.8-19.8 ms | 31-34 ms |

  That is **+4 to +5 ms at p99 and +13 to +15 ms at max**. The max with routing came within 2 ms of
  one whole tick (33.4 ms). Both arms ran on the same loaded host (load 25-90 on 56 cores), and the
  max difference is larger than the run-to-run spread of the baseline. An unpinned pair produced
  the opposite ordering (baseline p99 83 ms, routing 21 ms), which shows how noisy the host is, but
  it does not cancel the pinned result.

  **What the spike proves:** no lost and no repeated Program tick, continuous PTS on the routed
  output, and clean cuts. **What it does not prove:** that Program lateness is unaffected. That
  spike ran the CPU reference compositor for its aux canvases (about 100 ms per frame on 4 cores),
  a much heavier load than slice 1's identity and integer blit. Program protection is therefore
  measured per slice on mda001 against the bound in §10, not inferred from the spike.
- **When the aux thread was starved**, the routed outputs fell to 110 of 900 fresh frames. The
  spike's encoder thread gap-filled the rest at a constant PTS step. Program stayed at 900/900 and
  0 repeats. That shows the intended degradation order (§7). In production the hold lives in the
  picture bus slot (§4.2 step 6), not in a separate encoder gap-fill, and is bounded by the 60-tick
  degradation rule.
- **Second spike: subscription move between running encoders** (scratch, deleted; the operator's
  model). Three encoders ran on the same 30000/1001 tick counter, with the production
  `VideoRenditionEncoder` option set plus `forced-idr=1` and scene-cut off:
  - A: picture bus `program`, from tick 0;
  - B: picture bus `src:bars`, **opened live at tick 200** with absolute PTS 200;
  - C: `src:bars`, from tick 0, with other subscribers.

  Output X moved A → B at tick 210 and back B → A at 330 (a forced IDR on A, which A's other
  subscriber also received). Output Y moved A → C at 250. Each output was muxed to MPEG-TS from the
  subscribed packets, with no re-encode and no restamp. Results, identical for **libx264 and
  libx265**:

  - the parameter sets (SPS/PPS, plus VPS for HEVC) of B (opened 200 ticks late) and C were
    **byte-identical** to A's;
  - 450 packets per output, every PTS step exactly 3003, DTS = PTS;
  - the first packet after every move was a keyframe;
  - keyframes at 0/60/120/180, then at 210 and 330 for X, and at 250 for Y;
  - `ffmpeg -v error` decoded both outputs with **0 errors**;
  - the decoded luma average switched exactly at the move frame: X frame 209 = 69 and 210 = 183,
    329 = 183 and 330 = 69; Y frame 249 = 69 and 250 = 183.

  NVENC parameter-set identity and HLS/LL-HLS/FLV/MoQ consumers are verified in slice 1 on mda001
  (§9).
- **AAC move** (scratch): see §5.2. Two different-content streams spliced at a frame boundary
  gave a decoder transient 97-919 samples into the splice frame, with no click step. Hence the
  global frame grid and the same-signal boundary rule.
- **The first spike used its own libx264 wrapper** (with `forced-idr=1`), not `VideoRenditionEncoder`.
  The forced-IDR plumbing is slice 1 work (§4.2 step 2). Its claims are limited to MPEG-TS/H.264.
- **Not proven by the spike:** a GPU aux compose beside a GPU Program compose on the RTX 4060 (a
  shared device queue). That is a measured acceptance gate of slice 3 on mda001.

---

## 5. Audio

### 5.1 Rules

| Output's video feed | `audio = "follow"` (default) carries |
| --- | --- |
| Program | the program mix (today's behaviour) |
| Clean | the program mix |
| Preview | the PVW source's own audio |
| Source / VT / generator X | X's own audio. A source with no audio (solid, clock) gives silence; bars give the 1 kHz line-up tone (`crates/multiview-cli/src/pipeline.rs:4405-4410`) |
| Layout L | L's `audio` attribute: `program` (default, so routing a layout changes no one's audio versus today), `none`, or `source:<id>` of one of its cells. **As built (slice 3, §10.1): the program mix**; stored layouts carry no `audio` attribute yet, and the plan says which audio the feed carries (`follow_audio`) |

An explicit `audio` overrides follow: `program`, `source:<id>`, `tracks:[...]` or `none`. Audio
follows the *feed*, so when a take changes the video feed, a `follow` output's audio changes on the
same tick.

### 5.2 Where routed audio comes from

There is no second decode and no second store read. Every source with audio is already a strip on
the program bus at gain 0 (`crates/multiview-cli/src/pipeline.rs:17548-17572`). Each tick, the bus pulls every strip's block
exactly once (`crates/multiview-audio/src/program.rs:386-395`). An `AudioStore` cannot be read twice (`crates/multiview-audio/src/store.rs:829`). A routed
output's audio block for tick T is therefore built on the bake consumer, right after `ProgramBus`
ticks, from:

- that tick's per-source clean blocks (`input_tracks()`); or
- the mixed program block.

**Audio uses the same two layers.**

- **Audio buses** carry PCM per tick. They are the program mix (`audio:program`), each source's
  own audio (`audio:src:<id>`), and a layout's audio (§5.1). The blocks come from the strips the
  program bus already pulls (above).
- **Encoded audio buses** are keyed by `(audio bus, AAC settings)`, with zero, one or many
  subscribers. Today one shared AAC encoder carries the program stream and every discrete track
  (`crates/multiview-cli/src/pipeline.rs:5795`, `crates/multiview-output/src/sink.rs:724`). That is the key `(audio:program, settings)` plus its tracks,
  unchanged with default config.
- **An output's audio subscription moves in the same take as its video, but in its own rebind**
  (`rebind_audio`, §4.3), keyed on the audio grid boundary G at or after the video move tick T
  (Rule 1 below), at most 21 ms later. Video is rebound at T, audio at G.

**Why audio needs its own rule.** Video moves at an IDR at tick T. Audio cannot move at the same
instant, for two reasons.

**AAC frames do not align with ticks.** An AAC frame is 1024 samples; a tick is 1601 or 1602
samples at 48 kHz and 30000/1001. A tick boundary and a frame boundary coincide only every 512
ticks (17 s).

**Two encoders have two frame grids.** Each encoder's frame grid starts at its own origin
(`audio_pts = 0` today, `crates/multiview-output/src/sink.rs:1141-1159`). Moving between two grids
mid-frame would duplicate or drop up to 1023 samples, and audio PTS would step unevenly.

**Rule 1: one global AAC frame grid.**

- Every encoded audio bus emits frames on frame boundaries `n × 1024` of the run's one sample
  counter (`SampleClock::total_at`).
- A bus opened live starts at the first grid boundary at or after `total_at(T0)`, via
  `starting_at(samples)` added to `AudioState`.
- So every bus has the same frame boundaries and the same PTS for the same samples.
- An output's audio moves at **grid boundary G**, the first frame boundary at or after
  `total_at(T)`. That is at most 1023 samples (21 ms) after the video move.
- Packets that start before G come from the old bus; packets from G come from the new one. The
  sample count and audio PTS are continuous by construction.
- The dispatcher's audio rebind keys on G, not on the video window.

**Rule 2: the same signal on both sides of G.** AAC overlaps consecutive frames (MDCT). A decoder
that receives frame G−1 from one encoder and frame G from another cancels the overlap cleanly only
if both encoders were coding the same signal around G. The spike (scratch) spliced two independent
AAC streams carrying different content: the decoded output was mixed from 97 to 919 samples into
the splice frame (no click step: largest sample step 379, against 381 in steady signal). So:

- **The output's audio moves onto a private encoded audio bus** for this take. It is fed the
  **old** audio up to G, so the boundary at G joins two encodings of the same signal. From G it
  crossfades old to new over one tick (§5.3), *inside that one stream*.
- When the take's destination is a **shared** encoded audio bus (another output already carries
  that audio with those settings), the private bus carries the new audio after the fade,
  sample-identical to the shared bus. The output then moves again, at the next grid boundary after
  the fade, from private to shared: the same signal, the same grid, so the boundary is clean. The
  private bus then closes. Subscribers of the shared bus never hear the fade.
  - **Encoder state, not just samples.** Two AAC encoders fed identical PCM can still differ at a
    frame boundary, through their MDCT history and bit-reservoir state. So the private-to-shared
    boundary at G′ is chosen at least 4 frames after the fade ends (85 ms), so both encoders have
    coded the same signal for longer than their history.
  - **As built (slice 2): a fixed rule plus a deterministic test, no runtime decoded check.** This
    deviates from the original plan of a decoded-identity check at run time. The rule: once a
    private bus carries the program mix again, no fade is pending or running, and it has been fed
    at least 4 AAC frames (4,096 samples) since its last fade ended, the output's program-audio
    slot moves back to the shared program stage at the next grid boundary G′ at or after
    everything fed (`rebind_audio(output, None, G′, None)`). When the dispatcher reports the move
    (`AudioApplied { key: None }`), the private bus closes: its stage retires and its job sender
    drops, never joined. Both encoders coded the identical post-loudnorm program PCM for at least
    4 frames before G′ (Rule 2). The acceptance criterion stays on the decoded output, but it is
    pinned by a test instead of measured per move
    (`a_private_bus_back_on_program_returns_to_the_shared_stream`): across G′, the maximum absolute
    difference between output 1 decoded and the shared stream decoded, over the 2,048 samples after
    G′, is at most twice their steady-state difference before G′. A bus that fails meanwhile
    returns through the dispatcher's `AudioFallback`. A take to a source and back therefore leaves
    no private bus after about 85 ms plus one fade.
  - Only the program mix returns to a shared stream: the shared program stage is the only shared
    encoded audio bus this build has. A private bus carrying another audio stays the output's own
    encoded audio bus (+1 audio encode, CPU) until the output's audio returns to the program mix.
- When no shared destination exists, the private bus simply becomes the output's new audio bus.

The private bus must open early enough to be warm at G: it opens when the take is admitted, which
is at least the video open time before T, so it has encoded several frames of the old audio before
G.

**Cost.** AAC is software (`aac`), not an NVENC session: a private bus costs about 2.7 % of one
core while it exists (§5.2 cost line), at most a few seconds per take. It is never refused for
encoder sessions. The plan shows it as `+1 audio encode (transient, CPU)`.

**Config identity.** Encoded audio buses with the same AAC settings produce the same
AudioSpecificConfig (profile, rate and channel layout). Slice 1 checks it byte for byte when a bus
opens, and a mismatch is `encoder-format-mismatch` (§4.2 step 4), as for video. The muxer's audio
init (FLV sequence header, fMP4 and MoQ init) is therefore unchanged by a move.

**Priming.** A live-opened bus's priming packet is never delivered: an output moves to it at G,
which is at least one frame after its first frame. A primed packet is the only negative-DTS
packet the dispatcher admits, and only at stream start
(`crates/multiview-cli/src/rendition_dispatch.rs:146-157`).

Default config gives today's single program AAC encoder and today's samples. It also starts on the
global grid, because today's encoder starts at sample 0.

### 5.3 Crossfade at a take

When a take changes an output's audio feed, the output's private encoded audio bus (§5.2) carries
the old audio up to grid boundary G, then a mix of old and new from G:

```text
out = old · cos(θ) + new · sin(θ)
```

θ rises from 0 to π/2 over **exactly** `SampleClock::total_at(T+1) − total_at(T)` samples: one output
tick, 1601 or 1602 samples at 48 kHz and 30000/1001, never a float. This is the equal-power envelope
of `GainRamp` (`crates/multiview-audio/src/mixer.rs:35-109`) that ADR-0104 §4 uses for AUTO, applied per output.

The ramp starts at G, at most 21 ms after the video cut, and lasts one tick of samples. It is
sample-accurate on the global sample counter.

**Where the encoded bus is shared:** the fade runs on the private bus only (§5.2), so other subscribers never hear it.

**Audio-only takes (slice 2).** A take that changes only an output's audio (`audio` without a
video feed) is adopted at the drain tick T. There is no fresh gate: a source without audio is
silence (§5.1). The private bus opens if absent (at the grid boundary at or after `total_at(T)`),
and the crossfade starts at the first grid boundary G at or after `max(total_at(T), warm, fed)`,
exactly as for a video take. The slot move at G is unconditional (no video move to follow). If the
bus's `AudioSpecificConfig` is not known yet, the bus keeps carrying the old audio and the fade's G
moves to the next grid boundary after the configuration arrives, so the move never lands before the
bus is checked. The take reports `applied` with the tick whose block holds G, once the bus has been
fed past G and the dispatcher reported the slot move. It is refused `encoder-not-ready` when the bus
fails, the configuration differs, the dispatcher drops the move, or 50 ticks
(`TAKE_PRIME_DEADLINE_TICKS`) pass first; a refusal restores the old choice and fades back. An
audio take that changes nothing applies at once. A combined take (video and audio) installs the
audio choice when the video move is issued, so the fade at G goes to the explicit choice; a
refused or superseded video move restores the previous choice. A video-only take keeps the current
choice: an explicit choice stays, `follow` follows the new video. A fallback to Program keeps an
explicit choice; `follow` follows Program.

**One fade at a time.** A change requested while a fade runs never overlaps it and never steps: it
starts from the running fade's target at the first grid boundary at or after the end of the
tick block in which that fade ends. A change not
yet started is replaced by a newer one (latest wins). The per-output state is O(1), whatever the
take rate.

### 5.4 Lip-sync for one-tick-delayed feeds

A `layout:<id>` or `bus:*` used **as a source** (§3) is at least one tick behind its sources. When
that feed's audio rides with it (for example a layout on Program via the M/E with
`audio = source:x`), the audio is delayed by the **measured** picture age:

- the age is `k = max(0, tick.pts − selected frame stamp)` in whole ticks, clamped at 0. The source
  frame stamp is the source-relative media timestamp retained with the selected picture, because
  `read_at`'s earliest-retained fallback can return a frame stamped after `now`
  (`crates/multiview-framestore/src/tile.rs:592-640`). The stamp is the layout
  canvas's own publish stamp (`T+1` PTS for the frame composed at T), while `source_times` reports
  the selected tile's source-relative stamp (`crates/multiview-engine/src/drive.rs:1810-1819`);
- the delay is `total_at(T) − total_at(T−k)` samples, read from a bounded, preallocated ring sized
  for 4 ticks (a ceiling of 4 × 1602 = 6,408 samples per channel at 48 kHz, 30000/1001; the exact
  span varies between 6,406 and 6,407);
- **the delay target changes only when a new k holds for 30 ticks** (hysteresis), so a transient
  aux lag does not move the audio;
- a delay change is a **sample slip by resampling**, not a crossfade. Crossfading a signal with a
  delayed copy of itself would comb-filter. The read position moves at a rate offset of at most
  0.5 % (about 8.6 cents, inaudible), using linear interpolation. One tick (1,601-1,602 samples)
  is absorbed in about 6.7 s;
- for k > 4, the picture is a held frame aging into STALE by the store's own rule (`crates/multiview-framestore/src/tile.rs:521-530`).
  A held picture has no lip sync to keep, so the audio stays at the 4-tick delay. When the picture
  is fresh again, the delay slews back to the new k as above.

A layout routed **directly** to an output is not delayed: it composes from tick T's stores and is
encoded as frame T.

### 5.5 How it composes with what exists

- **`audio-routing` stays the source of per-source gain, mute, program-bus membership and track
  naming.** An output's `audio = source:x` carries x's clean block with x's route `gain_db` and
  `mute` applied. It does not apply `include_in_program_bus`, which concerns the mix only.
- **An output's existing `audio.mode/tracks` stays valid.** `tracks` is now one value of the output
  audio feed. Default outputs keep exactly today's `auto | program | tracks` semantics and the one
  shared AAC encoder.
- **Any output gets any audio, independently.** Two outputs with identical settings can carry
  different audio: they subscribe to different encoded audio buses.
- **On a routed output**, the routed audio bus takes the program-audio stream slot. Discrete tracks
  stay on the encoded audio bus that carries them today.
- **Capability as built (slice 2).** The routed audio always rides the output's single
  program-audio slot (track 0 of its binding). So an HLS output carries exactly one routed track,
  and its discrete tracks are untouched. A `track:<name>` choice carries that track's input block
  without the route gain, exactly as the discrete-track encode does; a `source:<id>` choice applies
  the route's live `gain_db` and `mute`. The run publishes per output whether it has that slot
  (`RunOutput::program_audio`), so the control plane can refuse before enqueue. An output without
  it, and every audio take on a run without program audio, is refused `unroutable` by the engine.
  NDI, AES67 and display outputs have no packet binding with a program-audio slot in this build, so
  they are refused for audio: the control plane answers a typed `audio-unsupported` (409) from the
  plan before enqueue (§6.2). There is no NDI routed-audio path yet. Config validation keeps the per-transport rules
  (`Output::audio_capability`): a `{ tracks = [..] }` feed holds more than one track only where the
  transport carries tracks simultaneously (SRT, RIST, RTSP, multitrack RTMP); HLS/LL-HLS
  (select-one), NDI/AES67/display (no tracks), legacy RTMP and WebRTC (one) take at most one.
- **The rename propagation of ADR-R005 §4.3 extends to output audio feeds:**
  `propagate_routing_feed_change` (`crates/multiview-config/src/audio.rs`), the sibling of
  `propagate_routing_change`, rewrites `[[routing.output]] audio = { tracks = [..] }` to a renamed
  track and drops a removed one (an emptied feed becomes `program`). `PUT /api/v1/audio-routing`
  commits it in the same prospective document and reports it in `outputs_updated`.
- **Start-up re-applies a persisted audio feed.** An explicit audio feed in the config is admitted
  at start-up (`outputs_carry_program` no longer refuses it). The run starts every output on
  `follow` and, right after its routing handle is published, issues one **audio-only boot take**
  per output whose persisted audio is not `follow` (`Pipeline::issue_boot_audio_takes`, operation
  id `boot:audio:<output index>`). An audio-only take has no fresh gate, so there is no retry: a boot take
  that cannot be enqueued or is refused (an output without a program-audio slot, a multi-track or
  undeclared-track feed) is logged, the output stays on `follow`, and the persisted value is kept.
  When the same row also persists a non-Program video feed, the audio rides that output's video
  **boot take** instead (one combined take, `boot:<output index>`, see Restart below), so the two
  never supersede each other; if that boot take is given up, the router issues its audio alone as
  `boot:audio:<output index>` (no fresh gate), so a refused video never drops the persisted audio.
  Every boot id is keyed on the run's OUTPUT INDEX, never parsed from the config id (PR #352 round
  2): an HLS config id is a path and can be arbitrarily long, so a config-id-derived id risked
  truncation collisions or outright rejection by the take-id length check; the index is always
  short and fixed. Logs still name the config id for operators.

---

## 6. API and config

### 6.1 Config (backward compatible)

```toml
# Absent [routing.output] entry for an output = Program, exactly today's behaviour.
[[routing.output]]
output = "restream"
video  = { layout = "NewsOne" }   # | { bus = "program" | "preview" | "clean" } | { source = "vt1" }
audio  = "follow"                 # | "program" | "none" | { source = "cnn-usa" } | { tracks = ["eng"] }

[[routing.output]]
output = "srt-multiview"
video  = { source = "bars" }      # bars carries the line-up tone under "follow"

[[layouts]]                       # stored layouts gain an optional audio attribute
id = "NewsOne"
audio = "program"                 # | "none" | { source = "<a cell's source>" }
```

The existing `bus` field (`crates/multiview-config/src/routing.rs:236`) stays as an alias: `bus = "preview"` means
`video = { bus = "preview" }`. When both are present they must agree, or validation fails. The
desugar (`crates/multiview-config/src/lib.rs:1590-1600`) keeps writing Program.

**Audio rows (slice 2).** `audio` in a `[[routing.output]]` row is accepted at start-up and
re-applied by a boot audio take (§5.5). A take persists its audio feed with its video: an applied
audio-only take writes `audio` and keeps the row's video; a row that ends on Program video and
`follow` audio is removed (absent = the default). A boot outcome (any id under `boot:`, `is_boot_take`) is never persisted, applied or not.

A take is persisted **only after its `applied` outcome**, never on `refused:*` or `superseded`, under
the same config-mutation lock `apply-layout` uses (`crates/multiview-control/src/routes/mod.rs:811`). This differs from
`apply-layout`, which commits before the engine adopts (`crates/multiview-control/src/routes/mod.rs:876-901`): a route take can
still be refused by the fresh gate after the 202. A take back to Program removes the output's row, unless the boot file
routes that output elsewhere: then an explicit Program row is kept, so a restart does not re-seed the boot row.

**Restart (#329).** `routing.output` rows are **store-backed**: start-up takes them from the accepted
state (`desired.json`, where `persist_feed` committed them), not from the boot file. The other routing
tables (video, audio and subtitle crosspoints) stay restart-only and are spliced from the boot file as
before. Per output, the accepted row wins; a boot-file `[[routing.output]]` row seeds an output the
accepted state has no row for. The same rule applies to the accepted state, an `active.toml` resume and
a last-good fallback (`crates/multiview-cli/src/boot.rs`, `splice_output_routing`).

The engine itself always starts every output on Program. Right after the run's routing handle is
published, before the clock starts, it enqueues one **boot take** per output whose persisted feed is not
Program: `operation_id = "boot:<output index>"`, principal `system:boot`. A boot take goes through
the normal gate (fresh within 50 ticks, capacity), so a source that is not up yet is refused
`feed-not-fresh`. The router on the bake consumer then re-issues it at most once every 2 s, for up to
30 s after the run's first tick. This state is O(outputs), lives off the clock on the consumer that
already owns the take state machine, and needs no extra thread or timer. An operator take on the same
output ends the boot take for good. After the window, or on a refusal that cannot clear (unroutable,
format mismatch), the output stays on Program, a warning is logged, and the routing snapshot counts it
(`boot_takes_given_up`). A refused or expired boot take never deletes the persisted feed: the operator's
intent stays. An applied boot take is not persisted either: every boot id (`boot:<index>`, `boot:audio:<index>`) shares the one
`BOOT_TAKE_PREFIX` in `multiview-control`, and the outcome relay skips persistence for `is_boot_take` ids.

**What the operator sees when a boot take is refused.** `GET /routing` shows `video: {"bus":
"program"}` with tally `program` (what is on air) and `configured_video` with the persisted feed, each
redacted by its own read rule. The Outputs page shows the live feed (and the live `effective_audio` in the
Audio row) in the select and a "configured: X (not on air)" note. Start-up
admission (`outputs_carry_program`, the single start-up rule) refuses only a feed the engine cannot
carry at all: a layout, which validation already refuses until slice 3.

### 6.2 HTTP surface

The routing resource is extended rather than adding a new one. `/routing/{kind}/take` already
carries plan/take, the `Idempotency-Key`, BOLA on both ends, live-apply classes and the UI's
plan/take flow. An output crosspoint is a crosspoint. A separate `/outputs/{id}/feed` resource would
duplicate all of that and split the matrix UI over two APIs. Output CRUD stays restart-class for
*format*; the feed is routing.

```text
GET  /api/v1/routing                      whole routing state (new)
POST /api/v1/routing/plan                 now also accepts output targets; returns cost
POST /api/v1/routing/output/take          new kind "output"
POST /api/v1/routing/salvo/plan|take      several crosspoints, one tick (new)
```

`GET /api/v1/routing`, filtered per object for scoped principals. When the engine publishes a live
snapshot for an output, `video`, `tally` and `effective_audio` describe what is **on air** (the live
bus), and `configured_video` is the persisted feed. They differ after a refused boot take or a
fallback. Each field is redacted by its own per-object rule. Without a live snapshot (no run), both
fields are the configured feed and `state` is `configured`.

```json
{ "tick": 1843021,
  "outputs": [
    { "output": "restream", "video": {"layout": "NewsOne"}, "configured_video": {"layout": "NewsOne"}, "audio": "follow",
      "effective_audio": "program", "encoded_bus": "aux:NewsOne/h264-1080p", "state": "on_air",
      "since_tick": 1841990, "pending": null },
    { "output": "srt-multiview", "video": {"bus": "program"}, "configured_video": {"bus": "program"}, "audio": "follow",
      "effective_audio": "program", "state": "on_air", "since_tick": 0,
      "pending": {"video": {"source": "vt1"}, "held_ticks": 12, "operation_id": "…"} } ],
  "cells": [ … existing video/audio/subtitle crosspoints … ],
  "buses": { "picture": ["program", "aux:NewsOne"], "active_aux_canvases": 1, "max_aux_canvases": 2,
             "encoders": 3, "encoder_sessions": "6 of 12 in use", "dropped_ticks": 0 } }
```

**`POST /api/v1/routing/plan`** with an output target is a dry run:

```json
{ "target": {"kind": "output", "output": "restream", "stream": "video"},
  "feed": {"layout": "NewsOne"} }
```

The response gives the class, the cost and the refusals. `new_encoders` is `0` when the feed is
Program, when another output with the same settings already carries the bus, or when a live-opened
encoder for (bus, settings) still runs, a lingering one (§4.3) included: the take reuses it. The
engine publishes those keys in its readback (`live_keys`; failed keys excluded).

```json
{ "class": "class1",
  "cost": { "new_aux_canvases": 1, "new_encoders": 1, "encoder_sessions": "6 of 12 in use",
            "decode_resizes": ["cnn-usa"] },
  "refusals": [] }
```

Possible refusals (typed, RFC 9457 `type` suffixes):

- `capacity` (with `needed` and `available` per resource);
- `feed-cycle` (with `path`);
- `unknown-feed`;
- `encoder-format-mismatch` (internal fault, §4.2 step 4);
- `switcher-required` (Preview or Clean without an M/E);
- `output-kind-unroutable`;
- `audio-unsupported` (no program-audio slot, a transport without discrete tracks, or more than
  one track).

The class is `class1` for every feed change, because the format never changes (§4.2). A format
change is not offered here.

**Audio in plan and take (slice 2, as built).** `target.stream` is `video` or `audio`. `feed` is the
video feed; `audio` is the full audio feed, externally tagged like the config `audio`:
`"follow" | "program" | "none" | {"source": "<id>"} | {"tracks": ["<name>"]}`.

- `stream: "video"` + `feed` (+ optional `audio`): a video take, with the audio taken together.
  Absent `audio` keeps the output's audio choice (slice-1 bodies, `audio: "follow"` included,
  behave as before).
- `stream: "audio"` + `audio`, no `feed`: an **audio-only take**; the video is untouched.
- Any other combination is 422 with a detail naming the missing or extra field.

```json
{ "target": {"kind": "output", "output": "restream", "stream": "audio"},
  "audio": {"source": "cnn-usa"} }
```

A track resolves to its `[audio].routes[].target_track` route `input_id`. Only one track is
takeable: the routed audio rides the output's single program-audio slot (§5.5), so
`{"tracks": [a, b]}` is 422 `audio-unsupported` ("This output carries one routed audio feed;
choose one track"). An unknown source or track is 422 `unknown-feed`. An output without a
program-audio slot (`RunOutput::program_audio == false`: NDI, AES67, display, or a run without
program audio) is 409 `audio-unsupported` ("This output cannot carry a routed audio feed"); a
`tracks` feed on a transport whose `Output::audio_capability()` delivery is `None` is 409
`audio-unsupported` too. The plan reports the same refusals in `refusals`.

The plan's cost gains `audio_encoders` (`0` or `1`) and `audio_cost`: `1` and
"+1 audio encode (transient, CPU)" when the take changes what the output carries and the output has
no private audio bus yet; `0` (and no `audio_cost`; the UI says "No extra encoder") when the target
is what it already carries or a private bus already runs. The engine readback carries per output
the carried audio, the pending take's audio and whether a private bus runs. `GET /routing` keeps
`audio` as the persisted choice; `effective_audio` comes from the live readback when present, and
`pending.audio` shows a pending take's audio; all redacted per §6.3. `route.output` is unchanged
in shape and covers audio-only takes.

**`POST /api/v1/routing/output/take`.** The body is the same as plan: a take carries a video feed,
an audio choice, or both (`stream: "audio"` is an audio-only take). It requires an
`Idempotency-Key`. The response is
`202 {operation_id, status: "accepted"|"pending"|"settled", adopt?: "next_tick", outcome?, tick?}`.
`accepted` (with `adopt: "next_tick"`) answers only the request that enqueued the take. A replay of
the key answers the same `operation_id` with `pending` (no outcome yet) or `settled` (plus the
recorded `outcome` and its `tick`); it never carries `adopt` and never enqueues again.

The take's idempotency record is body-blind. It is keyed by principal (API key id), method and path
plus the raw key (the `IdempotencyKey` extractor in `crates/multiview-control/src/concurrency.rs`),
so two principals that send the same raw key get two separate takes. A reused key with a
**different** body is still a replay of the first operation: nothing is applied a second time, and
clients must mint a new key for every distinct take. A replay returns the recorded `operation_id`
and, once known, its terminal outcome (`applied`, `superseded`, `refused:*`), never a fresh 202 that
implies the feed is on air.

The replay decision is owned by a **take-scoped** store
(`OutputRoutingControl` in `crates/multiview-control/src/output_routing.rs`), not by the
process-global `IdempotencyStore`. Each record holds `{operation_id, take, outcome}`. The route does
not use the global store at all: other routes `release`/`rebind` keys there, and a take's replay
must not depend on them. The take store is bounded at 4096 records in total and 256 **per principal**.
A **pending** record (one with no outcome yet) is never evicted, so a key answered `accepted` always
replays its own operation while that operation is pending. Under pressure, **settled** records are
evicted oldest first. When a principal reaches its own cap, its own oldest settled record goes first. If
all of that principal's records are pending, that principal gets `503 idempotency-capacity` and other
principals are unaffected. At the global cap, the oldest settled record of any principal goes. Only
when all 4096 records are pending does the store fail closed for everyone. This is the documented
trade-off: **a replay of an evicted (settled) key is a new take**, because the store no longer knows
the key. Clients already must mint a new key per distinct take, and a replay long after its settlement
re-applies a feed the operator already chose. A record is also removed when its own enqueue failed
(`engine-busy`, `output-kind-unroutable`), which frees the key for a retry. The control-side
`route.output` subscriber writes the outcome when the engine publishes it. A salvo reserves its key
only after every member is authorized and validated. So a denied or invalid salvo burns no key, and
its replay can never return a 202 for an operation that never enqueued. The outcome arrives as the realtime event
`route.output {output, operation_id, tick, outcome}`, with `outcome` one of:

- `applied`
- `superseded`
- `refused:feed-not-fresh`
- `refused:feed-cycle`
- `refused:capacity`
- `refused:encoder-not-ready`
- `fallback:aux-failed`

The event is correlated by a new `CorrKey::Route { output }`. Today's video, audio and subtitle
takes stay uncorrelated (`crates/multiview-control/src/realtime.rs:209-222`) until they move onto the same event.

**`POST /api/v1/routing/salvo/take`** takes a list of crosspoints: output feeds plus the existing
cell, audio and subtitle crosspoints. It is validated as a set: all authorized, no cycle, the total
cost admitted. Every member is authorized **before** the idempotency reservation and the enqueue,
and any denial is a 403 that enqueues nothing. The salvo is adopted **at one tick or not at all**:

- if any output feed in it is not fresh at the deadline, the whole salvo is refused and nothing
  changes;
- if a single take for one of its members is adopted before the salvo's tick, the salvo is refused
  as `superseded` as a whole;
- admission (capacity and cycles) is re-checked at adoption, not only at plan. A salvo with no output
crosspoints keeps today's salvo semantics. The stored `Salvo` document (`crates/multiview-config/src/salvo.rs:59`)
gains `output: Vec<OutputRecall>`, the RT-16 shape reused.

### 6.3 Authorization (per object, both ends)

A take or plan requires:

| Object | Requirement |
| --- | --- |
| Destination | Role `Write` (`principal.role.require(Action::Write)`, as `crates/multiview-control/src/routes/routing.rs:151`) **and** both axes of the output: `authorize_scope(principal, AuthzScope::ObjectAndOutput { object: output, output })` (#329). The object axis (`scoped_object_ids`) is the one the output routes use (`crates/multiview-control/src/routes/outputs.rs:77,110`). The output axis (`scoped_output_ids`, ADR-W026) is checked as well, so a key confined to some outputs can neither plan nor take another, nor read its row or its events |
| Feed `source:x` | `authorize_object(principal, x)` with Read (`crates/multiview-control/src/auth.rs:336`) |
| Feed `layout:L` | Read on L **and on every source its cells bind**. A layout picture shows those sources' pixels, so a principal limited to L could otherwise route a source it cannot read |
| Feed `bus:*` (Program, Preview, Clean) and `layout:*` cells binding `bus:*` | `authorize_scope(Program("main"))` plus `authorize_object(me1)`, as `authorize_refs` does (`crates/multiview-control/src/routes/switcher.rs:99-112`). **This deliberately replaces per-source Read**: a bus shows whatever the M/E selects, now or later, so the grant is the Program scope itself. Only principals that already hold Program scope can route a bus |
| Audio feed `source:x` | `authorize_object(principal, x)` |
| Audio feed `program`, and `follow` of a bus video | the bus rule above: `authorize_scope(Program("main"))` plus `authorize_object(me1)` (`follow` is covered by the video end) |
| Audio feed `tracks:[t]` | `authorize_object(principal, t)` **and** `authorize_object(principal, <t's route input_id>)`: the track carries that source's audio |
| Audio feed `none`, `follow` | nothing beyond the output (and the video end, when present) |
| Salvo | every crosspoint independently, all before enqueue |

The audio-feed rules are the same as `may_read_audio` in `GET /routing` (plus the track's route
input), so readback never discloses an audio feed a take would refuse. They run before existence:
an audio source or track the caller may not read is 403 whether or not it exists.

**The rule is checked on every change, not only at the take.** A layout routed to an output can be
edited after the take. The principal making a change is checked against every output the change
affects:

- **A layout update or apply that adds a cell source** (`update_layout`, today authorized only on
  the layout id, `crates/multiview-control/src/routes/mod.rs:331-332`) also requires, when that layout is currently an output's
  feed (directly, or through `layout:` cells), that the editor has Write on each such output and
  Read on the added source. Otherwise the edit gets 403 `routed-layout`, naming the affected outputs
  the editor may read and a count of the others. The editor who can read the source and publishes
  it onto an output is accountable for that exposure.
- **One source-closure function** computes every source a feed shows, transitively through
  `layout:` cells and `bus:` cells (through the M/E's current selection). It is used by:
  - output takes;
  - **PVW/PGM/AUTO selects.** A select of `layout:L` requires Read on L's whole closure. Today
    `authorize_refs` checks only the selected id (`crates/multiview-control/src/routes/switcher.rs:102-104`), and slice 4 extends it;
  - layout edits. An edit of a layout that is in any output feed's closure **or** in the current
    PVW/PGM selection's closure requires Read on the added sources and Write on the affected
    outputs.

  So whatever reaches a bus was selected by a principal who could read all of it. An output
  carrying a bus shows whatever the M/E selects; that is the deliberate Program-scope grant in the
  table above.
- **The engine records the taking principal's id** with each output's current feed (in `GET /routing`
  for auditors with whole-system access), so any later exposure can be traced.

**The same redaction applies to every body:** `GET /routing`, plan responses, 409 bodies and
`route.output` events.

- Outputs and cells the principal may not read are omitted.
- A feed, a `buses.picture` entry, a `decode_resizes` entry, a capacity `holders` entry or a
  `feed-cycle` path node the principal may not read becomes `{"redacted": true}` or a count, never
  an id.
- Encoder-session occupancy (`"N of M in use"`) is shown only to whole-system principals
  (`require_unscoped_for_whole_system`). A scoped principal gets its own cost (`+0` or `+1`
  encoder) and a boolean `fits`. Its capacity refusal reads "No free encoder session for this
  output", without counts.
- `route.output` is delivered with `AuthzScope::ObjectAndOutput { object: output, output }`, the same two axes
  as the REST check. `GET /routing` omits the rows that fail this rule.
- Authorization runs before existence, as the existing routes do (`crates/multiview-control/src/routes/routing.rs:164-169`,
  `crates/multiview-control/src/routes/switcher.rs:288-289`). So an id the caller may not read gets 403 whether or not it exists.

### 6.4 Abuse: take floods

The engine takes at most one effective cut per output per tick, because the latest take wins at the
drain (spike: about 20,000 takes caused 4 cuts and no clock effect). There is one pending take per
output **across audio and video**: an audio-only take supersedes a pending video take and vice
versa (the older one reports `superseded`). An audio change that arrives while a fade runs waits
for that fade's end (§5.3), so a flood of audio takes is at most one effective audio change per
output per tick and never two overlapping fades. Forced IDRs are a bitrate cost,
so the control plane limits takes to 2 per second **per output** and 10 per second **per
principal**. Forced IDRs are limited **per encoded bus** (§4.2 step 1): one per 2 s, shared with the
viewer-join/PLI path.

`crates/multiview-ffmpeg/src/encode.rs:208-216` documents a caller-owned floor of at least 2 s for forced keyframes. That floor
is for viewer-join and PLI requests. A take uses the same 2 s per-bus floor, enforced at adoption. A
take within it moves at the bus's next natural IDR (at most one GOP). Each forced IDR costs one deep copy of the frame
(`crates/multiview-ffmpeg/src/encode.rs:310-318`), at most 2 per second per output. A take over either limit gets 429 with `Retry-After`. The existing per-IP limiter
(`crates/multiview-control/src/limits.rs`) still applies first. Idempotency keys bound replays.

The take mailbox is bounded (64) and **shared by all principals**: when it is full, every
principal's take gets 503 `engine-busy`. The per-principal limit keeps one principal from filling
it, because 10 takes per second drain in under a tick.

**Breaking change.** `POST /commands/apply-layout` on a run with `[switcher]` now answers 422
`switcher-owns-program`. Today it answers 202 and breaks the M/E (`crates/multiview-control/src/routes/mod.rs:756-786`,
`crates/multiview-engine/src/switcher_hook.rs:66`). Its optional `target: {output}` alias runs the output take's full path: both
authorization ends, idempotency, the limits and persistence only after `applied`. It does not use
`apply-layout`'s layout-only check (`crates/multiview-control/src/routes/mod.rs:802`) or its commit-before-adopt
(`crates/multiview-control/src/routes/mod.rs:876-901`). The 422 `switcher-owns-program` is returned **before** the idempotency
reservation (today the route reserves first, `crates/multiview-control/src/routes/mod.rs:815`), so a refused call does not burn
the key.

---

## 7. Cost, limits, admission (invariant #9)

Measured on the build host (Xeon Gold 6132, under load). Compose numbers come from the spike's
`bench` mode: 60 composes, the first 10 discarded.

| Work | Per frame | At 30 fps |
| --- | --- | --- |
| CPU reference compositor, 1280x720, 6 cells, 1 core | p50 198 ms | not viable (about 6 cores) |
| same, 10 cores | p50 44 ms (6-cell), 42 ms (1-cell) | over the 33.4 ms budget |
| same, 1920x1080, 10 cores | p50 85 ms | not viable |
| Integer box blit (ADR-0103 wall algorithm), 1280x720, 6 cells, 1 core | p50 9.4 ms | 28 % of one core |
| same, 1920x1080 | p50 14.1 ms | 42 % of one core |
| One-cell identity (tile = canvas size and tag) | about 0 | about 0 |
| Stereo AAC 128k encode | about 0.9 ms | 2.7 % of one core |
| NVENC 1080p30 H.264 session (mda001, existing) | 3.3-3.8 ms latency | +1 of the driver's session cap |

**Consequences:**

- **The CPU reference compositor cannot run aux canvases at full cadence.** It is a correctness
  reference, and it costs about 200 ms per 720p frame on one core. In the default (GPU-free) build,
  aux canvases use the GPU-free integer path in **every** build, including mda001, until slice 3's
  measurement says otherwise. The identity fast path covers same-size sources. A layout or a
  letterboxed source uses the wall's integer box scaler; samples are copied, because every tile
  already carries the canvas tag (§2.4). A 6-cell 1080p layout costs 14.1 ms per frame on one core.
  wgpu aux composition (with borders, fit modes and the full colour pipeline) is an **optional
  upgrade in slice 3**, enabled only if it passes the Program protection bound (§10).
- **On mda001** the 4060 runs 5 NVENC sessions at 21 % encoder load. The driver limits sessions
  per system to a moving number (12 on current drivers; `docs/architecture/hardware-and-efficiency.md:155`),
  probed through `nvmlDeviceGetEncoderSessions`. A take adds an encoder session only when its
  destination encoded bus does not exist yet ("+1 encoder"). A lingering bus closes after 10 s and
  frees its session.

**Admission.** A take, salvo or config apply is admitted only if all of these hold:

1. `active_aux_canvases + new ≤ routing.max_aux_canvases` (default 2; 0 disables aux canvases);
2. on the CPU path, each new aux canvas passes the CPU rule above;
3. a take that needs a new encoder fits `probed_free_encoder_sessions − non_routed_sessions`,
   checked at plan and again at the open. Here `non_routed_sessions` is computed from
   the config, not assumed: 1 for the wall when `MULTIVIEW_MOQ_WALL=1`, plus
   `webrtc.preview_max_focus` WHEP encoders, plus the optional preview ladder's rungs. On mda001
   that is 1 + 2 = 3. With today's 2 program encoders, and 12 sessions per system on the current
   driver, 7 are left for routed encoded buses. `routing.max_encoders` (default 6) caps the total.
   The refusal reads, in the operator's terms: "This output needs its own encoder and the GPU has
   no free encoder session (N of M in use)";
4. the number of decode resizes forced by routing stays within `routing.max_decode_escalations`
   (default 2), with the plan showing their MP/s.

The plan shows the arithmetic. A refused take returns 409 `capacity` with
`{resource, needed, available, holders: [outputs whose feeds hold aux canvases]}`, redacted per
§6.3, so the operator sees what to free. The UI renders that as the disabled reason (§8).

**Never degrade Program.**

- Program is composed on the clock thread and never waits for the aux thread. Since #1156 the aux thread is woken before that compose (`before_compose`).
- The aux thread runs at lower OS priority.
- Aux work may finish before or after Program reads the M/E store. The M/E picture uses the exact T+1 PTS, so timing cannot change Program's T sample. GPU queue contention still requires the R3 chaos test and release gate.
- If the aux thread falls behind, it composes the newest waiting tick and skips the older ones, and ticks
  are dropped at a full capacity-4 channel (both counted as `routing.dropped_ticks`). Aux picture buses
  hold last-good on their picture bus. While a layout reads its own history, the thread takes every tick
  in order. After 60 consecutive held
  ticks the alarm `routing.degraded` is raised (§4.2 step 3).
- A feed that only lingering encoders read is not composed. Its encoder stays open on its last picture, and
  a take that adopts it composes it again (+0 encoders, one pass later). A layout with history goes on, and so does
  the picture bridge of a passthrough output, which has no fresh gate (#745).
- If Program's own lateness p99 over a 10 s window exceeds 50 % of the tick, the aux thread halves
  its cadence (composes every second tick; picture buses hold) until the window recovers. It never
  touches Program.
- **On the GPU this is a scheduling argument, not yet a proof.** A wgpu queue is shared, and aux
  submissions can delay a later Program submission. Slice 3, the first slice that composes on the
  GPU off-clock, has a hard gate on mda001: the Program protection bound of §10, with two aux
  layout canvases active for an hour. If the gate fails, slice 3 ships on the
  CPU integer path, which slice 3 measures and gates first, and wgpu aux stays off. A second-GPU
  placement is not offered: one `AdmissionPick` pins compositor and decode per run
  (`crates/multiview-cli/src/pipeline.rs:4130-4180`). Slices 1-2 compose no GPU aux work.
- The spike shows this order holds: routed outputs at 110/900 fresh while Program had 0 repeats.

---

## 8. UI

The existing Routing page (`web/src/pages/RoutingPage.tsx`, built on `CrosspointGrid` in
`web/src/pages/approved/RoutingSurface.tsx:122-175`, which already shows real destinations with
"state Unknown, no readback") becomes a real matrix. It reads `GET /routing` for readback, which
removes the "Unknown". It follows the console conventions in `web/src/components/broadcast/`:

- `TouchAction` keys of at least 48 px with a visible `disabledReason`;
- `OperationFeedback`, where accepted is not applied and a timeout is not a failure;
- `ProducerStatus`, where the tick is the only truth;
- the global take lock, `useTakeLock` (`web/src/components/broadcast/BroadcastShell.tsx:19`).

Desktop sketch:

```text
┌ Routing ─────────────────────────────────────────────── [Video|Audio]  🔒 Take lock ┐
│ Feeds ↓  /  Destinations →  │ OUTPUTS               │ M/E me1   │ LAYOUT CELLS (NewsOne)│
│                             │ restream │ srt-multi  │ PGM │ PVW │ c1 │ c2 │ … │ c6     │
├ BUSES ──────────────────────┼──────────┼────────────┼─────┼─────┼────┼────┼───┼────────┤
│ Program                     │    ●     │            │  —  │  —  │ ○  │    │   │        │
│ Preview                     │          │            │  —  │  —  │    │    │   │        │
│ Clean                       │          │            │  —  │  —  │    │    │   │        │
├ LAYOUTS ────────────────────┼──────────┼────────────┼─────┼─────┼────┼────┼───┼────────┤
│ NewsOne                     │          │     ◐      │     │     │ ⊘  │    │   │        │
├ PLAYERS (VT) ───────────────┼──────────┼────────────┼─────┼─────┼────┼────┼───┼────────┤
│ vt1                         │          │            │     │     │    │    │   │        │
├ GENERATORS ─────────────────┼──────────┼────────────┼─────┼─────┼────┼────┼───┼────────┤
│ bars · solid · clock        │          │            │     │     │    │    │   │        │
├ SOURCES ────────────────────┼──────────┼────────────┼─────┼─────┼────┼────┼───┼────────┤
│ cnn-usa                     │          │            │ PGM │     │ ●  │    │   │        │
│ times-square (failed)       │    ⊘     │     ⊘      │  ⊘  │  ⊘  │ ⊘  │    │   │        │
└─────────────────────────────┴──────────┴────────────┴─────┴─────┴────┴────┴───┴────────┘
 Plan: NewsOne → srt-multiview   class1 · +1 canvas (1 of 2) · +0 encoders
 [ Plan ]  [ TAKE ]   Last: restream ← Program at tick 1841990 (applied)
```

**Crosspoint states** (each with an accessible name and a tooltip):

| Glyph | State | Meaning |
| --- | --- | --- |
| ● | `on-air` | the destination carries this feed (readback tick advancing) |
| ◐ | `planned` | selected and planned, not taken |
| ◌ | `pending` | taken, held by the fresh gate; shows held ticks out of 50 |
| ○ | `available` | a take is allowed |
| ⊘ | `disabled` | with the reason: `not-fresh` · `would-cycle` · `capacity (needs 1 encoder, 0 free)` · `not-authorized` · `switcher-required` · `unroutable-output (ndi build missing)` |
| — | `n/a` | the destination cannot carry this feed kind |
| ? | `unknown` | no readback, or the tick stopped |

**Page states:**

- `loading`;
- `live` (tick advancing);
- `stale`: tick frozen for more than 2 s. Takes stay enabled, with an "engine not confirming" warning;
- `disconnected`: management connection lost. Takes are disabled;
- `read-only`: the principal lacks Write;
- `salvo-arming`: multi-select, then "Take all".

**Tally.** Each destination column header shows what it carries now, as **"PGM"** (follows the
switcher) or **"direct: cnn-usa"** (ignores the switcher). These stay distinct even when Program
currently shows cnn-usa. Each feed row shows a chip for
every output it is on (red for Program and the outputs carrying it, green for Preview).

The **Audio tab** has the same matrix, with audio feeds (`follow`, the program mix, each source, the
discrete tracks, `none`) against outputs, the program bus channel and discrete tracks. `follow` shows
what it currently resolves to.

**Take lock.** When locked, a take that changes a destination currently carrying Program opens the
existing confirm dialog (`web/src/pages/RoutingPage.tsx:300-342`).

**Phone.** Use the existing two-step `DestinationPicker`, then `SourcePicker`.

**Outputs page shortcut** (`web/src/pages/OutputsPage.tsx`). Each output card shows two always-visible
rows:

```text
Video  [ Program (follows the switcher) ▾ ]  on air since 12:04:31     Audio  [ Follow (program mix) ▾ ]
       Plan: bars direct → +1 encoder (6 of 12 encoder sessions in use)   [ Take ]
```

The dropdown is grouped Buses / Layouts / Players / Generators / Sources, with disabled items and
their reasons. Choosing an item runs plan, shows the cost line, and offers [Take]. The outcome uses
`OperationFeedback`.

**Audio row as built (slice 2, `web/src/pages/OutputAudioRow.tsx`).** The select starts on the
persisted choice (`GET /routing` `audio`); `follow` reads "Follow (<effective audio>)". Groups:
Follow; Program mix; Silence; Sources (the sources the page already loads for the video row);
Tracks (`GET /api/v1/audio-routing` `selectable_tracks` without `prog`; while that is unknown the
group is omitted and the row says so). Choosing an item runs plan with `stream: "audio"`, shows
the `audio_cost` line or "No extra encoder", shows a refusal as the Take key's disabled reason,
and [Take] posts the audio-only take with an `Idempotency-Key`; the outcome uses the same
`OperationFeedback` pattern as the video row. Output CRUD stays restart-class for format, and the callout says so; the feed
row is live.

---

## 9. Test plan

**Unit tests:**

- config: absent `[routing.output]` desugars to Program;
- `bus` alias agreement;
- feed validation (unknown ids, Preview without an M/E);
- `audio` follow resolution for every feed kind;
- cycle detection over buses and layouts, including through the M/E selection;
- plan cost arithmetic and admission;
- rename propagation into output feeds;
- the per-output take limiter.

**Engine integration** (`crates/multiview-engine/tests`, `ManualTimeSource` + `CooperativePacer`, the
`switcher_slice2.rs` harness style):

- a take adopts on exactly the next processed tick;
- latest-wins and the `superseded` outcome;
- the fresh gate holds and then refuses at 50 ticks, with the last-good feed kept;
- the generation-keyed IDR lands on the first new-feed frame even when the cut frame is dropped;
- gap fill keeps one frame per tick;
- a layout-as-source is one tick behind with a fresh gate;
- a cycle found at the tick is refused.

**Media checks** (`multiview-cli`, a real libav encode, as `actual_h264_pipeline_http` does). For an
H.264 and an HEVC output, ffprobe asserts:

- a constant PTS step and DTS = PTS across 5 cuts;
- `K` exactly at the cut ticks;
- identical SPS/PPS bytes across the cuts;
- no `EXT-X-DISCONTINUITY` in the HLS playlist;
- colour tags unchanged.

Also checked:

- a subscription move: the destination encoder (existing or opened live at T0) has byte-identical
  parameter sets, the output's first packet after the move is a decoder-ready RAP, the PTS step is
  constant, and the stream count is unchanged;
- a live open never holds the bake consumer (an injected 2 s encoder open: Program unaffected,
  consumer offers dropped for the new worker only);
- the dispatcher registers a new key before its first packet; an unbound or unknown key's window
  is dropped and counted, and Program delivery is never aborted; a key whose time base differs from
  the cadence is refused at registration;
- AAC private-to-shared move: the decoded-identity criterion across G′, and the 2 s lifetime
  fallback;
- a close (EOF, flush, join) runs on the reaper; an injected 3 s flush does not move the
  consumer's tick;
- two takes on adjacent ticks against one free session: one is admitted, the other refused, never
  both;
- linger-close after 10 s and reuse within 10 s;
- a held aux frame keeps its old generation, so the IDR lands on the first produced new-feed frame
  (drops injected at the seam);
- more than 8 dropped aux ticks do not trip the consumer's `FRAME_SUBSTITUTION_LIMIT`;
- **consumer stall:** a stalled bake consumer substitutes each picture bus's own last frame and
  generation, never Program pixels into another bus's encoder;
- **aux sizing:** routing a 640x360-planned source raises its decode to canvas size through the
  handover, and the plan's `decode_resizes` and MP/s match;
- **colour parity:** a routed source is byte-identical to the same source on a full-canvas Program
  cell;
- a dead aux thread falls back to Program with an IDR;
- `forced-idr=1` gives a true IDR (`is_idr`) on libx264 and NVENC, and a decode of the cut GOP
  references nothing before the cut;
- per protocol, as each slice ships it: HLS segment rotation at the IDR and no discontinuity;
  LL-HLS init and part stability; TS PCR and continuity counters; FLV with no new sequence header;
  WebRTC RTP timestamp continuity; MoQ group start at the IDR.

**Audio checks:**

- the crossfade spans exactly `total_at(T+1) − total_at(T)` samples at 30000/1001;
- no sample over the old or new peak;
- `follow` switches on the video tick;
- the measured-age delay for layout-as-source (sample-exact at k = 1, ramped when k changes under
  injected aux lag);
- AAC move: audio PTS step constant (1024 samples per packet) across every move, including
  private-to-shared; no duplicated or missing samples (sample-exact compare against the PCM fed);
  no sample step above the steady-signal maximum; AudioSpecificConfig byte-identical;
  every encoded audio bus's frame boundaries are multiples of 1024 on the global counter.

**Chaos and soak** (owed by an invariant #1/#10 change; none may be skipped):

1. **Take flood:** 2,000 takes per second across all outputs for 10 minutes (almost all of them
   get 429). Program emits exactly
   the expected tick count with contiguous PTS. Program lateness meets the Program protection
   bound of §10 against the same run without routing (on the CI host for the test, on mda001 for
   acceptance).
2. **Failing feeds:** routed sources die, reconnect and flap every 2 s during takes. Never a stale
   or black frame on a routed output: pixel-probe each frame against the expected feed.
2b. **Cross-principal effects:**
   - one principal flapping takes onto a bus that another principal's output subscribes to adds at
     most one extra IDR per 2 s to that output;
   - round-robin takes cannot hold more than the per-principal encoder cap;
   - scoped principals never see session counts or unreadable bus ids.
2c. **Ongoing authorization:**
   - a layout edit that adds an unreadable source to a routed layout, or to the current PVW/PGM
     layout, is refused (403 `routed-layout`);
   - a principal with Program scope but no Read on S cannot select a `layout:` that shows S onto
     PVW or PGM, directly or through nested `layout:` or `bus:` cells;
   - redaction holds on plan, 409 and event bodies.
3. **Wedged aux thread:** blocked forever on the first frame. Program gets every tick with
   contiguous PTS. Routed outputs hold last-good, raise `routing.degraded` at 60 ticks and fall back
   to Program with an IDR at 150 ticks. A take pending at the wedge gets its terminal
   `refused:feed-not-fresh` at 50 ticks, driven by the bake consumer (the
   `a_blocked_wall_worker_costs_the_output_clock_zero_ticks` pattern).
4. **Panicking aux thread:** the same, plus a drop guard marks the feeds failed.
4b. **Open storm and GPU interference (mda001):** 1 take per second for 10 minutes, each needing a
   new encoder, alternating with moves back (each open serialised, each bus lingering and closing).
   It passes when the Program protection bound holds, Program's encoders report no
   `OfferRejection::Overloaded`, and the session count never exceeds the reservation.
5. **Wedged encoder:** only the outputs on its encoded bus lose windows (dispatcher isolation). A
   wedged live open: the take is refused at its deadline and the output keeps its feed.
6. **mda001 soak:** 1 h with the HLS output on a layout and SRT on a source, a take every 30 s.
   ffprobe continuity on both. Program tick lateness meets the Program protection bound of §10. NVENC
   sessions match the plan's count.

---

## 10. Slices

Epic: #303.

Each slice is one PR, shippable alone and visible to the operator. Acceptance is measured on mda001
after deploy (deployment by the lead under RULES). Risk class: R3 for slices touching the
clock-adjacent path, otherwise as `scripts/classify.sh` says.

| # | Slice | Gives the operator | Risk / crates | Does NOT yet do |
| --- | --- | --- | --- | --- |
| **1** (#304) | **Route preview, program, VT, bars or a source to any output, live, from the Outputs page and the API**: each output on its own, also when outputs share settings | The operator's named items except layout. Audio follows (`follow`), with a crossfade. "On Program" and "source direct" are distinct | R3. `multiview-config` (feed fields, `bus` alias), `multiview-engine` (aux thread with one-cell canvases: identity or CPU letterbox; picture-bus slots; take state machine on the bake consumer), `multiview-output` (`forced-idr=1`, force-keyframe, `starting_at(T0)` for video and AAC), `multiview-cli` (encoder registry keyed by picture bus + settings, live open off the clock, linger-close, dispatcher `rebind` at a window, per-bus substitution, routed audio buses), `multiview-control` (`GET /routing`, `output` take kind, `route.output` event, BOLA on the object axis, limits), `web` (Outputs page feed rows) | Layouts as feeds, Clean, explicit audio selection, salvos, the matrix page |
| 2 (#305) | Explicit audio feed per output (`program`, `source`, `tracks`, `none`) live; Clean bus to an output (part 1 built: Clean bus, plan counts lingering encoders as +0, HLS discontinuity at a changed-set move; part 2 built: the engine's explicit audio choice, audio-only and combined takes, one fade at a time, return to the shared program stream, config validation and rename propagation; part 3 built: the HTTP `audio` feed and `stream: "audio"`, audio-feed authorization, `audio-unsupported`, the plan's audio cost, audio persistence, boot audio takes from config, and the Outputs page Audio row) | "how do I route audio?": any source's audio alone on any output, live | R2-R3. `multiview-cli`, `-config`, `-control`, `web` (Audio row) | Layout audio attribute (slice 3) |
| 3 (#306) | Route a stored layout to an output (GPU aux canvas + CPU integer path), admission and cost in plan, the `routing.degraded` path | "layout": NewsOne on the HLS output while the switcher stays on | R3. `multiview-engine`, `-cli`, `-control`, `web` | Layout on the M/E, buses inside layouts |
| 4 (#307) | Layout-as-a-source on the M/E (PVW/PGM/AUTO); `bus:program` and `bus:preview` cells; cycle refusal; first-slice restriction removed; `apply-layout` semantics | "in, around, through" (#243) | R3. `multiview-engine`, `-cli`, `-config`, `-control` | More than one M/E |
| 5 (#308) | Crosspoint matrix Routing page (video + audio, tally, all states), output salvos (`/routing/salvo/*`, `Salvo.output`) | One screen for everything, atomic multi-output takes | R2. `web`, `multiview-control`, `-config`, `-engine` (salvo adoption) | — |

**Program protection bound: acceptance for every slice.** Measured on mda001 over at least 10
minutes with N routed feeds active, against the same 10-minute measurement with none:

| Measure | Bound |
| --- | --- |
| Program tick lateness p50 | within +1 ms |
| Program tick lateness p99 | within +2 ms |
| Program tick lateness max | within +5 ms, and below half a tick (16.7 ms) |
| `frames_repeated` (ticks behind) | 0 |
| HLS video | every packet's PTS delta is 3003 |

Program tick lateness is not exported today. Slice 1 adds the measurement: a histogram of emit time
minus deadline, at the point `state_of` runs, and a `frames_repeated` counter
(`crates/multiview-engine/src/runtime.rs:354-361`) on the metrics endpoint. This one bound is the
Program protection bound everywhere in this note (§7, §9). Every R3 slice also owes its chaos/soak
tests (§9). Slice 1 runs: the take flood (1), failing and flapping feeds (2), cross-principal
effects (2b), ongoing authorization (2c), a wedged aux thread (3), a panicking aux thread (4), the
open storm (4b), a wedged encoder and a wedged live open (5), and the mda001 soak (6).

**Slice 1 acceptance on mda001:**

- Two outputs with identical settings, both on Program. Take one to bars: the other keeps Program,
  with no restart. PTS is continuous on both, the moved output's first packet after the move is an
  IDR, and the plan said "+1 encoder" beforehand. Take it back to Program: "+0 encoders", and the
  bars encoder closes after 10 s.
- From the Outputs page, take the SRT output to bars, then to `vt1`, then Preview, then Program,
  and take the HLS output to `cnn-usa`.
- ffprobe on each stream: PTS step constant, `K` at each cut tick, SPS/PPS unchanged, no HLS
  discontinuity.
- The SRT and HLS audio follow (1 kHz tone on bars).
- The Program protection bound above, with both outputs routed (N = 2).
- NVENC sessions are +1 while an output is on a picture bus no other encoder carries, as the plan
  said; they return to 5 within 10 s of the move back.
- Measure whether NVENC parameter sets are byte-identical across a live-opened encoder and the
  running one, and show that the move is correct in either case (§4.2 step 4).
- A take to the failed `times-square` is refused at 50 ticks while the output keeps its feed.

**What slice 1 gives the operator, by his own words:** **preview, program, VT, bars, source**, on
any output, live. **Not layout.** Layout needs an N-cell compose, which on mda001 means a second
GPU compose beside Program, and that is unproven. It ships in slice 3 under its own gate.

Slice 1 is the least engine risk:

- no GPU work is added (identity or a CPU integer blit, §2.4);
- no encoder or binding changes (§4.3);
- audio uses blocks the bus already produces (§5.2).

**Mapping of old backlogs and issues:**

| Item | Fate |
| --- | --- |
| RT-12 `OutputRef` / output identity | **Reused** (`crates/multiview-config/src/routing.rs:280-298`; the stable output id addresses the feed) |
| RT-12 sink-mover through `PacketRouter::move_sink` | **Reused as the idea, rebuilt on the production dispatcher**: a take is a dispatcher rebind at a window boundary (§4.3) |
| RT-13 seamless output←program splice (GP-7) | **Superseded for routing** by the raw switch (§4.1); still separate for ADR-0030 passthrough |
| RT-15 make-before-break output migration | **Still separate**: format changes only, never a route take |
| RT-16 mixed salvo | **Reused**: shape of `OutputRecall` in slice 5 |
| RT-17 matrix UI | **Superseded** by slice 5 (same intent, on `GET /routing` readback) |
| SW-27 (aux buses via RT-12) | **Superseded**: aux = an aux canvas of the same Program (slices 1-4) |
| GP-1 `is_idr`, GP-6 `RestampAccumulator` | Not needed for routing; unchanged |
| #144, #154, #155, #156 (shared encoded-packet carrier) | **Still separate**; routing does not depend on them |
| #145 (IDR egress splicer) | **Superseded for routing**; stays for passthrough |
| #146-#149 (Class-2 MBB, migrate route) | **Still separate** (format migration) |
| #150, #151 (audio rendition registry, per-output selection) | Routed audio encoders (slices 1-2) use #150's keying if it has landed; otherwise slice 2 builds the minimal per-output form. The registry's other renditions stay in #150 |
| #152, #153 | Still separate |
| #203 (HEVC SRT carries H.264) | Encoders are now keyed per codec (`crates/multiview-cli/src/pipeline.rs:2830-2842`); verifying and closing #203 belongs to its owner. Route groups are keyed by each output's own settings, so routing cannot reintroduce it |
| #216 (per-output encoder settings) | Still separate; encoded buses key on its settings once #216 lands |
| #243 | **Delivered by slice 4** (slice 3 for the wall-on-output half) |

### 10.1 Slice 3 as built (#306)

PR 1 (layout to an output, live) builds, and deviates from §2.3 and §7 as stated here:

- **The compose path is the CPU integer path in every build** (`crates/multiview-cli/src/aux_layout.rs`),
  never wgpu. It mirrors the reference compositor's geometry exactly: cell rectangles
  (`cell_dst_rect`), nearest-neighbour `floor(d * src / dst)` scaling, ascending-`z` order, a 2x2
  chroma block taken from its bottom-right pixel, per-cell `on_loss` slates built once at canvas
  size, and the canvas background encoded once. Samples are copied, never converted: every tile
  carries the canvas tag (§2.4). A routed layout and the same layout on a CPU Program differ by at
  most one code value per sample with identical geometry
  (`aux_layout::tests::a_routed_layout_equals_the_same_layout_on_program`, odd edges included).
  The wgpu aux upgrade stays behind §7's hard gate and is not built.
- **What the integer path does not draw.** A layout with a translucent cell (opacity below 1) is
  refused at plan and take (`422 layout-not-admissible`). A tile with an alpha plane or a colour
  tag other than the canvas tag shows its cell's slate (counted), never opaque or mislabelled.
- **Authorization (§6.3).** A layout take or plan needs Read on the layout AND on every source its
  cells bind (one generic 403 otherwise); the readback shows a layout feed only under the same
  closure, computed from the accepted library (an unknown layout is redacted).
- **Geometry corner cases** match the reference: a cell whose floored rect is zero wide or tall is
  drawn at the source's own size, clipped to the canvas; a 2x2 chroma block takes the chroma of its
  bottom-right pixel from the last cell covering it. All index arithmetic is overflow-free (a canvas
  over 65534 composes and returns).
- **A re-take of an edited layout** swaps the body the canvas composes and requests an IDR on that
  layout's encoders (within the per-key force floor), so the edited picture starts on a clean
  random-access point.
- **Resolution on the control plane.** The take resolves the stored layout from the accepted
  library, solves it, and applies the `apply-layout` pinned-canvas gate (a layout authored for
  another canvas is `422 layout-not-admissible`; an unknown one `422 unknown-feed`). The engine
  receives the solved body with the take; the aux thread only composes.
- **Per-output format (#342).** A routed layout is composed once at the canvas, like Program;
  an output with a non-canvas format converts it on its own key's worker (`ConvertLive`), so one
  layout canvas serves outputs of every format.
- **Admission (§7 rule 1).** `routing.max_aux_canvases` (`[routing] max_aux_canvases`, default 2,
  0 disables routed layouts, at most 8; restart-only like the rest of `[routing]` outside its output
  rows). It counts distinct layouts held by
  other outputs; the output's own current layout does not count (the take replaces it). The plan
  refuses `aux-capacity` (409 at take, with the counts for whole-system principals only) and
  reports `new_aux_canvases`; the router re-checks at adoption (`Refused(Capacity)`). Two outputs
  on one layout share one canvas and, with equal settings, one encoder (+0).
- **Failure.** A held layout canvas degrades at 60 ticks and falls back at 150, and a failed aux
  thread moves every layout output to Program at once, exactly as for one-cell buses. A dead cell
  shows its slate; it never makes the layout un-fresh.
- **Cost, measured (build host, one core).** 1080p, 6 cells: see the PR for the release p50
  (`aux_layout::tests::a_1080p_layout_compose_costs_less_than_a_tick_on_one_core` prints it).
- **Live edits (PR 2).** Every committed `PUT /layouts/{id}` is re-resolved on the control plane
  and handed to the router (`LayoutChange::Edited`). The changes are coalesced per layout id in an
  inbox of at most 64 ids, and the newest revision wins. A change for a layout that composes now is
  never evicted. Another evicted change raises a watermark, so a take older than that change fails
  closed. The router drains the inbox with `try_lock`, so it never blocks. It applies at most 8
  changes per tick, and changes for composing layouts go first, so an on-air edit applies on the
  next tick unless more than 8 composing layouts change at once. A take older than a change that
  still waits in the inbox is refused too. The router swaps the body that every output and pending take on that layout composes,
  from the next tick, and requests an IDR on its encoders (within the per-key force floor). Outputs
  whose audio follows re-resolve the layout's `audio` attribute. An output whose move lands
  after an edit follows the body that landed. An output whose move off an edited layout is refused
  follows the layout's current body. It is not a take: no outcome, no
  persistence change. Every resolved body carries a process-wide revision: a take takes it before
  it reads the library, and an edit or delete takes it after its commit. A take queued with a body
  older than a later edit or removal of its layout is refused (`refused:unroutable`), and so is a
  take that races a commit. The router remembers the latest state of 64 layouts. When it forgets
  one, a take that is not newer than the forgotten state fails closed. Such a take can neither revert an edit nor air content its taker
  was not authorized for. Authorization (§6.3): such an edit or delete needs Write on every output
  the layout feeds, and an edit also needs Read on every source the new body binds. Otherwise the
  request gets a 403 `routed-layout` (one generic refusal, naming nothing).
- **Delete, rename and an edit that no longer routes (PR 2).** A deleted layout, or an edit that
  makes it unroutable here (another canvas, a translucent cell), sends `LayoutChange::Removed`: a
  take priming onto it is refused (`refused:unroutable`), and every output on it falls back to
  Program at an IDR (`fallback:aux-failed`, the same path as a failed aux feed). Its encoder lingers
  and closes like any unused key. A layout id is immutable (`PUT` never renames); a rename is a new
  layout plus a delete, so the delete moves the outputs to Program and the persisted `{layout = id}`
  row is kept as the operator's intent (start-up shows it as configured, not on air).
- **The layout `audio` attribute (PR 2, §5.1).** A stored layout body may carry
  `"audio": "program" | "none" | {"source": "<id>"}` (`LayoutAudio`; absent = `program`, never
  serialized, so existing bodies are unchanged). A source must be bound by one of the layout's cells
  (validated at solve, so at apply, plan and take). `follow` on a routed layout resolves to it in the
  engine (`AudioSource::follow`), the plan (`follow_audio`: `program`, `none` or `source`; the
  audio cost uses it) and the configured readback (`effective_audio`).
- **Aux sizing (PR 2, §2.4).** The router publishes the cells of every composing layout into an
  `AuxSizingSlot` whenever its layout feed set or a body changes (never per tick). Every decode that
  follows the Program layout sizes against the Program layout plus those cells (per-axis supremum),
  through the existing settle/handover path (1.5 s settle, 5 s spacing, at most 2 handovers). So a
  routed cell's source decodes at that cell's size; a routed-only source no longer decodes at the
  640x360 unbound size. `routing.max_decode_escalations` is not separately enforced: the layout
  canvas cap bounds the extra cells.
- **Program-lateness back-off (PR 2, §7).** The aux thread reads Program's wait-free lateness
  histogram (`ProgramMetricsSlot`) on each tick it receives. When the p99 of a 10 s window
  exceeds half the tick, it composes only even ticks; every routed picture holds on odd ticks. A
  window back under half restores the full cadence. While halved, a picture one tick old is fresh,
  so routed outputs neither degrade nor fall back. A canvas that stops publishing still counts as
  held every tick and falls back. Readback:
  `RoutingSnapshot.aux_halved`. It never touches Program.
- **Still not built:** a persisted layout feed is not re-taken at start-up (no boot take: its body
  lives in the layouts library, which start-up does not resolve). The output starts and stays on
  Program, and the readback shows the layout as configured but not on air. A persisted layout feed
  does not refuse a start (`outputs_carry_program` accepts every feed). The wgpu aux path stays
  behind §7's hard gate.
- **Salvos** do not drive output takes on main (`Salvo` has no output recall); layout feeds in
  salvos belong to #308.

### 10.2 Routed layouts carry the multiview overlay layers

A routed layout is a multiview in its own right, so its aux canvas carries the same per-cell
chrome as Program: the source name, the per-input audio meter, the state flag (LIVE / STALE /
RECONNECTING / NO SIGNAL / IDLE…) and content-fault badge (BLACK / FROZEN / NO AUDIO), the tally
border, the clock, and optional safe-area markers.

- **Per-layout setting.** A stored layout body may carry
  `"overlays": {"labels", "meters", "flags", "tally", "clock", "safe_area"}` (booleans,
  `LayoutOverlays`). Absent, or a key absent, is the default: every layer on except `safe_area`.
  Unknown keys are refused at solve. All six off is a **clean** layout: no bake runs at all.
  It is edited on the Layouts page (Layers). A live edit swaps the body like any other edit (§10.1).
  A separate "clean variant of the same layout" feed is not built: a second stored layout with
  every layer off gives the same picture.
- **Where it runs.** On the `routing-aux` thread, right after the integer compose of that layout
  (`aux_overlays::LayoutOverlayBake`), with Program's `OverlayBaker` and region-limited
  `apply_overlays_to_nv12`. Never on the clock and never on the bake consumer. One bake per layout
  canvas: every output on `aux:<id>` shares the one baked frame (+0 for a second subscriber).
- **Inputs, all wait-free.** The cell states come from the same `TileStore::read_at` the compose
  made this tick. Meters, content faults and the Program source set come from one
  `SwapCell` snapshot the bake consumer publishes after its own bake, only while some routed layout
  bakes (one relaxed load otherwise). Preview tally comes from the M/E PVW selection slot. The aux
  thread reads the newest snapshot; it never waits for the consumer. Meters and tally are
  normally one tick behind Program's; while the consumer falls behind, the snapshot ages with it
  (no bound is claimed — the picture never waits for it).
- **Content faults.** For a source on Program the badge is exactly Program's own verdict (its
  declared probes, latches and silence). For a source shown only on routed layouts, the layout
  detects BLACK / FROZEN itself on the aux thread, from the frames the compose already read, with
  the source's declared black/freeze probe (threshold, zone, dwell, latch) or Program's defaults,
  built by the same helpers (`fault_probes.rs`). NO AUDIO and the meters come from the program
  bus's per-input taps only: a source on no audio route shows an empty meter and no silence badge.
- **Cell budget.** A layout with more than 64 cells composes and publishes without overlays
  (warned once, counted); the layouts API is unchanged.
- **Draw order and occlusion.** Cell chrome is emitted in the compositor's draw order (ascending
  `z`), so higher cells' chrome paints last; a cell wholly covered by one opaque higher cell draws
  no chrome. A partly covered cell keeps its full chrome, drawn over the covering picture. Labels
  are capped at 64 characters (Program too).
- **Bounded signals.** The aux thread publishes the set of sources its baking layouts bind
  (only when that set changes); the consumer's snapshot holds only those sources, and its live
  meter map forgets a source 5 s after it leaves the bus.
- **Tally.** Red border for a source on Program, green for a source on Preview; with flags on,
  the state chip also reads `PGM` / `PVW` (meaning is never colour alone).
- **Failure.** A bake error publishes the un-overlaid picture (counted, warned once); it never
  holds the bus. A panic in a bake is a panic of the aux tick: the existing §4.4 fall-back to
  Program applies. A source dying mid-bake shows its slate and NO SIGNAL; the layout keeps one
  frame per tick.
- **Parallel bakes.** The aux thread composes every layout first, then bakes them: one layout
  bakes on the aux thread itself; two or more bake in a `std::thread::scope`, one scoped thread
  (`routing-aux-bake`) per layout beyond the first, at most `MAX_AUX_CANVASES_LIMIT` (8). The
  scope joins before anything is published, so each layout still publishes exactly one frame per
  tick. Composes stay sequential, so an aux tick costs the sum of the composes plus the slowest
  bake plus the scope's spawn overhead. A panic in a scoped bake propagates out of the scope and raises `failed` (§4.4).
- **Cost, measured** (release build, shared and loaded 56-core host, 1920x1080, a 1+8 NewsOne
  layout, every default layer): compose 3.7–5.8 ms, bake 17.6–26.5 ms (mostly the region blend of
  `apply_overlays_to_nv12`). Two such layouts, parallel: mean 21–26 ms per aux tick, worst
  29–34 ms (sequential would be 36 ms mean, 82–108 ms worst). That fits a 25 fps tick; at
  29.97/30 fps a loaded host can reach the §7 back-off (every second tick, routed pictures hold),
  never Program. Clock isolation is pinned by `two_baking_layouts_never_hold_the_live_clock`
  (live drop-on-overload policy: the clock counts every tick, every tick is delivered or accounted
  as shed, both layouts bake); `two_routed_layouts_with_overlays_never_cost_program_a_window` is
  the exact-delivery variant. A cheaper bake (GPU overlay or a cached static chrome layer) is a
  follow-up.
- **Layout as an M/E source** (#307, lane layout-me): the composed `layout:<id>` source runs the same
  bake before it is published, so a layout taken to Program through the M/E carries its layers.
  Built with that slice, not here.

---

## 11. Interactions and open points

- **Network front door (ADR-0107).** No interaction: routing changes what an output carries, not
  how sockets are bound. WHEP and MoQ output viewers see the cut as in §4.2.
- **Output clock on its own thread** (planned). The only clock-side code this design adds is one
  `try_send` in `before_compose`. It moves with the clock unchanged. The aux thread is already an OS
  thread.
- **Not resolved:**
  - Issue #795 marker-based validation is still required: compare tick, key, caption, meter and PCM impulse markers across Program, Clean, preview, NDI, display, routed and Cast outputs during take, bake stall and reconnect. Record content, per-tap A/V skew, duplicate subtitle burn, clock waits, and paired resource/continuity measurements against the same fixture and host. No such measurements are claimed by this matrix.
  - The GPU cost of an aux canvas beside Program on the RTX 4060 is unmeasured. Slice 3 has a hard
    acceptance gate: Program lateness p99 is not worse.
  - Multiple M/Es and outputs at a different cadence or size remain ADR-0030 work.
  - Rejoining the shared encoder after returning an output to Program happens only at restart
    (§4.3).

---

## 12. The patch panel (ADR-0110)

This chapter is the contract for every slice after ADR-0108 slice 2. It is governed by
[ADR-0110](../decisions/ADR-0110-patch-panel.md) and the operator's model of 13 Nov 2026 quoted
there. Where it differs from §1-§11, this chapter wins; §12.12 lists exactly what is superseded.
Citations are to `main` at 2c29aa8d.

### 12.1 What differs on main today

| # | Today | Evidence | The patch model |
| --- | --- | --- | --- |
| 1 | An output carries one video feed and one audio feed | `OutputCrosspoint` `crates/multiview-config/src/routing.rs:224-244`; `OutputTarget { output, stream: video }` `crates/multiview-control/src/routes/output_routing.rs:44-58` | An output declares typed slots: N video, N audio, N subtitle, as its medium allows; each slot is patched alone |
| 2 | Every output is at the Program canvas size, cadence and colour | one `Canvas`, `crates/multiview-config/src/schema.rs:159-172`; §2.2 above ("not the operator's request") | Each output owns its format; a format change resets that output only |
| 3 | A routed source is always decoded and re-encoded through a one-cell canvas | `crates/multiview-cli/src/routing_aux.rs:300-356` | Passthrough when the compressed stream matches the slot; otherwise one decode per source, one convert per (picture, format), one encode per (picture, format, settings) |
| 4 | PGM/PVW select sources directly | `SwitcherVerb::{SelectPreview, SelectProgram}(SourceRef)`, `crates/multiview-engine/src/switcher_control.rs:72-82` | PGM/PVW select numbered mixer inputs; the patch decides which source is behind each input |
| 5 | A salvo recalls a layout, cell sources, tally, UMD | `crates/multiview-config/src/salvo.rs:59-77` | A salvo also applies many patch crosspoints (video, audio, subtitle; outputs and mixer inputs) at one tick, atomically |
| 6 | Persisted output routing is replaced by the boot file at start | `running.routing.clone_from(&boot.routing)`, `crates/multiview-cli/src/boot.rs:126` (#329) | The patch is store-backed accepted state; readback is the engine's live state |

Passthrough building blocks exist and are tested but have no production caller (none of them is
the passthrough clock of §12.5: `GuardedPacketSource` pulls the demuxer on its emitting thread and
`RestampAccumulator` is ADR-0030's offset clamp, not `dts = tick`; slice D reuses the slate bake,
the liveness thresholds and the RAP scan, and builds the clock itself):
`GuardedPacketSource` (`crates/multiview-output/src/guarded.rs`), `BakedSlate`
(`crates/multiview-output/src/slate.rs:184`), `RestampAccumulator`
(`crates/multiview-output/src/restamp.rs:40`), `PacketLiveness`
(`crates/multiview-framestore/src/liveness.rs:223`), `Demuxer::open_with_interrupt`
(`crates/multiview-ffmpeg/src/demux.rs:407`) and the strict-RAP scan
`idr::is_self_contained_idr` (`crates/multiview-ffmpeg/src/idr.rs:93`). Ingest decodes on the
source's own thread and only publishes frames (`ingest_loop`, `crates/multiview-cli/src/pipeline.rs:14669`);
there is no compressed tap.

### 12.2 Objects

```text
                       VIDEO / AUDIO / SUBTITLE planes (breakaway)
 SOURCES                              DESTINATION SLOTS
 ───────                              ─────────────────
 camera / network input   ─┐          MIXER me1                OUTPUTS (finite, declared)
 VT (media player)         │          in1  in2 … inN           hls-1:  video[0] audio[0] audio[1] subtitle[0]
 CG / graphics, web        ├─patch──► (video+audio each)        srt-1:  video[0] audio[0]
 generators (bars …)       │                                    vert-1: video[0] audio[0]     (9:16 cover)
 layout:<id>               │          PGM / PVW select an input
 me1.program  me1.preview  │          number; Program, Preview,
 me1.clean                ─┘          Clean are again SOURCES of the patch
```

- **Source.** Anything that produces essence: every configured source (`SourceKind` already covers
  cameras, network streams, media players, graphics/CG, web capture and generators), every stored
  layout as `layout:<id>`, and the mixer's buses `me1.program`, `me1.preview`, `me1.clean`. Each
  source has up to one video essence, any number of audio essences (its tracks, by index or
  language) and any number of subtitle essences (`CaptionSource`, `crates/multiview-config/src/schema.rs:1782`).
- **Mixer input slot** `me1.in<N>`. One video and one audio slot (audio default `follow`). Declared:

  ```toml
  [[switcher.mix_effects]]
  id = "me1"
  program = "main"
  program_input = 1
  preview_input = 2
  [[switcher.mix_effects.inputs]]
  number = 1
  label = "Source 1"                 # operator label shown on the panel
  video = { source = "abc-news" }    # absent = unpatched (black, silent)
  [[switcher.mix_effects.inputs]]
  number = 2
  video = { source = "vt1" }
  ```

  Absent `inputs`: today's behaviour, every source is selectable by id and `program_source` /
  `preview_source` stay required. With `inputs`, `program_input` and `preview_input` are required
  and name the starting inputs (each must be patched); `program_source`/`preview_source` may then be
  omitted and, when present, must equal the source patched to that input. Input numbers are 1-64,
  unique. Selecting an unpatched input, and unpatching the input on PGM or PVW, are refused.
  Inside the engine the M/E state machine selects input references, so a CUT's flip-flop swaps
  inputs, and the switcher hook resolves the input to its source through a fixed-size table owned by
  the tick driver (a bounded, allocation-free lookup on the clock); a re-patch of the PGM input
  rebinds the Program cell at the adoption tick exactly like a punch.
- **Output** with typed slots and its own format (§12.3).
- **Crosspoint**: `{ plane, source, destination }`, where `destination` is `me1.in<N>` or
  `<output>.<plane>[<i>]`. The patch is the set of crosspoints; each destination carries at most one.
- **Follow.** An audio slot set to `follow` carries the audio of the source on its paired video
  slot (`audio[i]` pairs with `video[i]`, else `video[0]`); for a bus it is the program mix
  (ADR-0108 §5.1, unchanged).
- **Cycles.** A layout cell or mixer input that (transitively) contains the bus that shows it is a
  cycle: `me1.in3 ← me1.program` is refused at plan and at adoption (`feed-cycle`), as §3.

**As built in slice A (#341).** Two narrowings of the text above, both kept on purpose:
`program_source`/`preview_source` stay **required** with inputs declared (they must equal the
sources patched to `program_input`/`preview_input`; the start-up admission rule still binds the
one Program cell to `program_source`), and with inputs declared no source id may start with `in:`,
the engine's spelling of an input reference. An applied patch persists the table, keeps the
starting input numbers and moves `program_source`/`preview_source` (and the placeholder Program
cell) to the sources now behind them; live PGM/PVW selections are not persisted, as before. Patch
outcomes ride `switcher.operation`; a dedicated `patch.take` event is a follow-up.

### 12.3 Output format and slots

```toml
[[outputs]]
kind = "hls"
id = "hls-1"
path = "/srv/hls/1"
[outputs.format]                     # absent = the Program canvas (today)
width = 1920
height = 1080
fps = "30000/1001"
scan = "progressive"                 # | "tff" | "bff"
color = "sdr-bt709-limited"          # a CanvasColor profile
pixel_format = "nv12"
aspect = "16:9"
fit = { mode = "contain" }           # | { mode = "cover", anchor = "center" } | { mode = "fill" }
[[outputs.video]]                    # absent = one slot with the output's `codec`
codec = "h264"
settings = { profile = "high", bitrate_kbps = 6000, gop_ticks = 60 }   # #216 shape
[[outputs.audio]]                    # absent = one slot, stereo AAC, today's encoder settings
channels = 2
sample_rate = 48000
codec = "aac"
language = "eng"
[[outputs.audio]]
channels = 2
language = "spa"
[[outputs.subtitle]]
format = "webvtt"                    # | "cea608" (in-band A53) | "dvb"
language = "eng"
```

A vertical output is `width = 1080, height = 1920, fit = { mode = "cover", anchor = "center" }`:
"centre zoom and clip" is the existing `FitMode::Cover` (`crates/multiview-core/src/layout.rs:14-22`)
with a centre anchor.

**Capability table per medium** (validation at config and at plan; slots beyond the medium are
refused `slot-medium-mismatch`). Audio rows follow `Output::audio_capability`
(`crates/multiview-config/src/schema.rs:3251-3290`) and `OutputCapability::for_transport`
(`crates/multiview-audio/src/capability.rs:100-113`); "N" means `TrackCapacity::Unlimited`.

| Output kind | video slots | audio slots | subtitle slots | video codecs | notes |
| --- | --- | --- | --- | --- | --- |
| `hls` | 1 (a ladder later) | N, select-one renditions (`SelectOne`) | N (≤ 8) WebVTT renditions (slice F, built) | H.264, HEVC | the production segmenter writes **MPEG-TS** segments (`MediaPlaylist::new(SegmentType::MpegTs)`, `crates/multiview-output/src/sink.rs:1458`); `SegmentType::Fmp4` exists in the playlist writer but is not selectable on the output yet. Passthrough needs an IDR within every `segment_ms` |
| `ll_hls` | 1 | N, select-one (`SelectOne`, as HLS) | N WebVTT (refused until fMP4 WebVTT parts land, follow-up) | H.264, HEVC | fMP4/CMAF parts with `EXT-X-MAP` |
| `srt`, `rist` | 1 in v1 (N PIDs later) | N simultaneous PIDs | N (DVB; A53 in the video), refused until built (follow-up) | H.264, HEVC, MPEG-2 | MPEG-TS |
| `rtmp` | 1 | 1; N when `multitrack = true` (Enhanced RTMP v2) | A53 in the video only, refused until built (follow-up) | H.264 (HEVC with Enhanced RTMP) | FLV |
| `rtsp_server` | 1 | N simultaneous | 0 | H.264, HEVC | |
| `webrtc` (WHEP), `whip_push`, MoQ preview | 1 | 1 (`AtMost(1)`, Opus) | 0 | H.264 | B-frames forbidden: a B-frame source never passes through |
| `ndi` | 1 (raw) | 1 PCM channel-map feed (no discrete tracks) | 0 | raw | no encoder; never passthrough |
| `display` | 1 (raw) | 1 LPCM channel-map feed (ELD-gated) | 0 | raw | progressive |
| `aes67` | 0 | 1 PCM channel-map feed | 0 | — | audio-only output |
| SDI (future) | 1 (raw, by SMPTE format) | channel pairs per SMPTE format | 1 (ST 2031/608 VANC) | raw | SMPTE frame rates only |

**Live change.** Editing `format` or the slot list is Class-2 for **that output only**: the output
is stopped and restarted with its new encoders and muxer (make-before-break where the sink allows
it, otherwise a short gap on that output), its encoded buses are re-keyed, and HLS writes
`EXT-X-DISCONTINUITY` with a new media sequence base, TS bumps the PAT/PMT version, fMP4/MoQ emit a
new init/catalog. The patch on the output's slots survives a reset when the new slot still exists;
crosspoints to removed slots are dropped and named in the response. Program, the mixer and every
other output are untouched; the plan states "resets output hls-1 (about N s)".

**As built in slice B (#342, part B1).** The config lives in `multiview-config::output_format`.
Slots are declared under `[[outputs.slots.video]]` / `[[outputs.slots.audio]]`, not
`[[outputs.video]]` / `[[outputs.audio]]`: `[outputs.audio]` is already the ADR-R005 audio
*selection* table, and TOML cannot make one key both a table and an array of tables. Declaring both
`audio` and `slots.audio` is refused. With `slots.audio`, the output's effective selection
(`Output::effective_audio`) is: slot 0 = the program mix (it names no `track`), slot `i > 0` = a
declared discrete track (`[audio]` route `target_track`). An audio slot's `channels` /
`sample_rate` / `codec`, when given, must be 2 / 48000 / `aac` (one AAC grid). A video slot carries
`codec` and `bitrate_kbps` (default: the output's `codec`, 4000 kbit/s); `settings = {…}` (#216)
comes later. `fit.anchor` is one of `center`, `top`, `bottom`, `left`, `right`, `top_left`,
`top_right`, `bottom_left`, `bottom_right`. Validation reports a typed message prefix:
`slot-medium-mismatch:` (more slots than `Output::slot_capability()` allows, a codec on a raw
output, a video slot on `aes67`) or `slot-format-unsupported:` (a codec the medium does not carry,
an fps other than Program's that is not an output rate (`num/den`, `den` 1 or 1001, 4..=120 fps) or is on a kind that does not convert (slice C, #343, §12.6), `tff`/`bff`, colour ≠ canvas (#310), pixel format ≠ canvas, an
anamorphic `aspect`, a size that is odd, outside 16..=8192 or above 3840×2160 in area, or a
non-canvas format on a kind slice B does not convert for: `webrtc`, `whip_push`, `ndi`, `display`,
`aes67`, `rtsp_server`). Only an explicitly declared slot codec is checked. Absent `format` and
`slots` give exactly the previous behaviour and serialization.

**As built in slice B (#342, part B3): live format reset of one output.**
`PUT /api/v1/outputs/{id}` whose ONLY effective change is `format` and/or
`slots.video[0].bitrate_kbps` on a running HLS output (TS segments) is applied live as a Class-2
reset of that output only. SRT and RIST stay restart-pending in this slice: their single session
muxer is never rebuilt, so a PAT/PMT bump there needs a session-muxer rebuild (follow-up #380). The answer is `x-multiview-apply: live`, the static note
"resets this output (about 1 s); Program and other outputs are not affected" (never the raw id), and an
operation id whose `route.output` outcome is `reset:applied` or `reset:refused:<reason>`.

"Effective" (review M-4): an absent `bitrate_kbps` is the run default (4000 kbit/s), and an explicit
canvas-size format with the default fit is the same as an absent one. A PUT whose format/bitrate differ
only raw is a no-op: committed and answered `apply: live` with no operation id and no reset. So is
an identical PUT (nothing changed; review R2-M1), never a restart.

The request order (review X2), so the store and the engine never silently disagree: validate → authz
(both axes) → rate limit → commit → submit.
- Submit refused as `restart-required`: the commit stands and the answer is `apply: restart` (the change
  applies at the next restart); the rate-limit slot is refunded.
- Engine busy (the reset mailbox is full): the previous body is re-committed (the store is back to what
  the engine runs), the slot is refunded and the answer is 503 `engine-busy`. If that rollback fails the
  answer is an explicit commit-indeterminate error, never a silent mismatch.
- Commit-then-submit is deliberate: a reset handed to the engine has no cancel, so a commit failing after
  a submit would leave the engine applying a body the store never took.

What the engine does (`crates/multiview-cli/src/output_routing_reformat.rs`):
- **Open off the clock.** A bounded `Reformat` command opens a new encoder on the routing-open
  thread: the SAME codec, the new size, fit and bitrate.
  - Program/Clean are converted on the key's worker (`ConvertLive`).
  - A routed source/PVW is re-keyed at the new feed format.
- **Make-before-break.** Once the encoder's first window is staged, the output is FORCE-moved onto it
  at an IDR; the old key feeds the output until the move lands.
- **Flagged change.** The move changes the decoder configuration, which the dispatcher signals:
  - HLS writes `EXT-X-DISCONTINUITY` at the segment the IDR starts;
  - the segment muxer is rebuilt with the next TS `tables_version`, so PAT/PMT `version_number` changes
    there. That is legal because the segment is discontinuous anyway.
- **New base key.** The new key becomes the output's base key (fallback) and never lingers while
  pinned. A previous reformat key no output uses lingers out and retires.
- **Later takes keep the reset settings** (review M-2). The output's rendition-settings index stays
  separate from its base key; the reset's ad-hoc settings are stored per output, so a later source/PVW
  take opens (or reuses) an encoder at the reset codec, size and bitrate.
- **The rebuilt muxer is seeded from the NEW encoder** (review V2). Its `StreamCodecParameters` ride the
  flagged change on the batch lease, so the rebuilt segment's PMT and stream declare the new size. A failed
  rebuild abandons the segment and recovers at the next RAP; it is never fatal. With a master
  playlist, the video-only rendition muxer is rebuilt the same way at the same segment (same new
  parameters, same single `tables_version` bump, handled before any redirect; review R2-V1), so
  the main and rendition playlists agree, and a failed rendition rebuild recovers alike. The
  master playlist is then re-rendered from the new parameters (RESOLUTION, BANDWIDTH, CODECS) and
  republished atomically after the media playlists carrying the reset segment; a failed rebuild
  keeps the old master until the recovery rebuild succeeds (review R3-1).
- **A refused move never leaves a gap** (review V1). Retiring a key a binding still reads first routes
  that binding through the RAP-gated fallback; an emptied stage never proves a window it does not hold.
- **Bounded.**
  - At most one reformat in flight per output: a newer one supersedes it.
  - It counts against `max_encoders` and the principal's own budget (`max_per_principal`), exactly
    like a take (`capacity`, review X1). A landed reformat key stays charged to that principal.
  - Its deadline is 150 ticks (`encoder-not-ready`); a failed or wedged open leaves the output on its
    old format.
- **Program and every other output are untouched:** no shared key changes and no clock work.
- **Same gate as a take:** the reset is authorized on the output axis (`authorize_output_end`) and
  rate-limited with the take limiter (one reset = one take, charged only when it reaches the engine).

What stays restart-pending, with today's `x-multiview-apply: restart` and why:
- **A codec change.** A new encoder family cannot splice into an existing TS elementary stream type.
- **An audio-slot change.** The muxer's stream layout is pinned for the session (ADR-R005 §3.3).
- **Any other field.**
- **Kinds that carry parameter sets out of band** (LL-HLS fMP4 init, RTMP FLV sequence header,
  RTSP/WebRTC SDP). A new configuration needs a new init/header that the running session cannot take
  without a reconnect; the router refuses `restart-required`.
- **SRT and RIST** (in band, but one long-lived session muxer: no rebuild with a bumped
  `tables_version` yet; follow-up #380).

The Outputs page shows the format and slots editor with the matching warning: "Applying resets
this output (about 1 s); Program and other outputs are not affected" or "Applies on the next
restart".

**As built in slice F (#345, part F1): subtitle slots, static patch.**
- **Config.** Slots are `[[outputs.slots.subtitle]]` (same reason as B1): `format` (`webvtt`
  default, `cea608`, `dvb`), `language` (1..=35 of `[A-Za-z0-9-]`), `name` (menu label, at most 64
  characters, no control character, no `"`) and `source` (the slot's patch: a declared source id;
  absent = unpatched, the rendition stays empty). At most 8 per output (`MAX_SUBTITLE_SLOTS`).
  `SlotCapability` carries `subtitle_max`, the formats the medium carries
  (`subtitle_medium_formats`) and the formats built for it (`subtitle_formats`):
  - `hls`: up to 8 `webvtt` slots, built.
  - `ll_hls`: `slot-format-unsupported` (fMP4/CMAF WebVTT parts are a follow-up).
  - `srt`, `rist`, `rtmp`: `cea608` / `dvb` are `slot-format-unsupported` "not built yet" (A53
    SEI injection and DVB-sub encoding are follow-ups); `webvtt` there is `slot-medium-mismatch`.
  - every other kind: any subtitle slot is `slot-medium-mismatch`.
  - An unknown `source` is refused at document validation (`subtitle slot i names unknown
    source`). An output without subtitle slots serializes exactly as before.
  - The effective menu labels (`SubtitleSlot::effective_name`: the name, else the language, else
    "Subtitles i+1") must be distinct within an output (RFC 8216 §4.3.4.1.1: every member of a
    group has a different `NAME`): two slots with `language = "en"` and no name, two equal names,
    or a name equal to another slot's fallback are `slot-format-unsupported` (`subtitle slot i
    name "…" repeats slot j's`).
- **Sink** (`multiview-output::hls::subtitle`, `PacketMuxSink::with_subtitles`). A subtitle slot
  forces the master/rendition layout like an audio rendition does. Slot `i` is a media playlist
  `subs<i>-g<gen>.m3u8` in the master's `GROUP-ID="subs"` (`DEFAULT=NO,AUTOSELECT=YES`,
  `NAME` = the slot's effective name; the sink also disambiguates any duplicate that reaches it
  unvalidated, deterministically, with a ` (i+1)` suffix); every `EXT-X-STREAM-INF`
  names `SUBTITLES="subs"`, and the master is published only once every subtitle playlist exists.
  At every video segment close each slot writes `subs<i>-<index>.vtt` (tmp + rename; the TS
  segment's index) and pushes it with the video segment's duration and start PTS, so the media
  sequence, discontinuities and PDT match the video playlist. Each rendition has one shared,
  non-negative `WebVTT` timeline: LOCAL zero is its first segment's start. Each file starts
  `WEBVTT` / `X-TIMESTAMP-MAP=MPEGTS:<n>,LOCAL:<l>`, where `l` is the segment start on that
  timeline (to the millisecond) and `n` is the 90 kHz PTS the segment's first video PES carries
  **as written** (read back from the video rendition's `.ts`, so the muxer's own offset is
  included; a test checks it against the real TS), moved back by the sub-millisecond remainder
  modulo 2^33 so the pair is exact and a 33-bit PTS wrap between segments stays on one timeline.
  Then the cues overlapping the segment (`SlotCues::publish`), with `&`, `<`, `>` escaped.
  Published segments are immutable and clients merge the cues of every loaded segment (hls.js
  de-duplicates only identical start/end/text), so no published interval may later turn false
  or overlap another copy. A cue whose end is known before its first publication carries its
  **total** display interval in every segment it overlaps (RFC 8216 §3.5; identical copies), so it
  has identical timestamps in each. A cue still open (end unknown) when a segment is published
  becomes *rolling*: that segment carries the piece `[max(start, segment start), segment end)`,
  each later segment the next contiguous piece, and the segment containing the close
  `[segment start, end)`. The pieces never overlap and their union is the display time, so a
  client sees exactly one copy at every instant (a test loads every segment together and counts
  copies). A piece never asserts display beyond **confirmed** cue state: the sampler publishes a
  lock-free per-output *accepted-through watermark* (`SubtitleFeed::mark_accepted_through`: the
  latest tick T such that every slot change observed at ticks ≤ T was accepted into the feed; it
  does not advance while any slot still holds a refused change), paired with the feed's accepted
  count. The sink's `drain_confirmed` confirms T only once it has received that many cues, and an
  open cue's piece then runs to `min(segment end, T)`; the rest is carried forward and the next
  piece starts at the uncovered point (subtitle publication may lag; video never waits). So a
  close or successor delayed by a full feed can never contradict an already-published piece.
  Staleness **fails closed**: display is never inferred from a timeout. If the watermark stays
  behind the segment start (or absent) for more than `MAX_WATERMARK_LAG_SEGMENTS` (2) consecutive
  closes, every close that withholds an open cue counts `SubtitleStats::watermark_stale`, but
  nothing of the cue is published past the confirmed point. A permanently dead sampler therefore
  shows the cue only up to its last confirmed instant: subtitles stop, video is unaffected. The
  only reconciliation state is each held cue's last published end, bounded by the 64 held cues
  per slot. When the watermark advances again, or the real close or successor arrives, the cue
  resumes with a piece starting at that end. The client's union therefore stays one copy,
  contiguous or gapped, never overlapping and never past the true close.
  A known cue whose close arrives after its time was already published is carried once by the
  next segment rather than lost. An empty segment gets a header-only file. Old `.vtt` files retire with the TS grace
  (`prune_prior_*`) only when named exactly `subs<slot>-<index>.vtt` (all-digit fields); rendition
  cleanup removes only manifests matching the exact generated grammar
  `subs<slot>-g<generation>.m3u8` (all-digit fields), so e.g. `subtitles.m3u8`,
  `subscriptions.m3u8` or `subs+1-1.vtt` are never touched.
- **Bounds.** Cue text is bounded to 4 lines and 512 bytes (`bound_cue_lines`: UTF-8 boundary
  safe, blank lines dropped, a fresh exact-size allocation, never the source's capacity). Its
  work is bounded too: it examines at most 16 source lines (blank ones included) and 4 KiB of
  source bytes (whitespace included), checking that budget before each next line and classifying
  whitespace only within the inspected prefix, so a hostile cue (256 KiB of padding, 100k blank
  lines) costs a fixed amount of work per tick (`BoundedLines::inspected_*`). The bound applies
  **before** the engine retains, compares or enqueues it: the resolver projects the active cue
  while borrowing it from the cue-store snapshot (`CaptionCueStore::with_active_at_generation`,
  `subtitle_slots::text_cue_lines`), so a bitmap cue is skipped without copying its pixels and
  a 256 KiB text cue costs a 512-byte copy. `SubtitleFeed::try_offer`/`offer` re-project any
  payload that is not already compact (defence at the public boundary), and `SlotCues::push`
  does too. The sink drains at most the feed's capacity per segment close (`drain` is capped:
  concurrent offers refill the channel while it drains, so an uncapped drain could collect without
  bound); the rest waits in the channel. The engine-to-sink `SubtitleFeed` is a 256-cue channel
  the sampler only `try_send`s
  into (never blocks). A change the full feed refuses is kept in a per-slot pending queue (at
  most 4) and retried non-blockingly on every later tick until accepted, so a close is never
  lost to a transient sink stall, even when silence follows; on overflow an unsent open cue
  superseded by its close goes first, then the oldest unsent closed cue (counted as a feed
  drop), never the close of a cue the sink holds open. The sink holds at most 64 cues per slot
  (drops the first-ending one). `SubtitleStats` counts feed drops, held drops, truncations and
  written segments (`PacketMuxSink::subtitle_stats`).
- **Engine** (`multiview-cli::subtitle_slots`). Each HLS output with subtitle slots gets a route
  table `Arc<SwapCell<Arc<[Option<String>]>>>` (slot → source, from config `source`; F2
  re-points it live, see §12.8 "As built in slice F (#345, part F2)"). Once per item the **bake consumer** (never the output clock; the hot-loop
  projection gains no work) reads the table, asks the source's caption store for the text cue at
  the picture the compositor latches for that tick (`TileStore::peek_at_with_source_time`: the same
  selection as `read_at`, without moving the prune watermark) and the bounded text projection of
  `CueStore::with_active_at_generation(pts, generation, ..)`. `SubtitleSlotSampler` turns the samples
  into cue changes on the output timeline (`MediaTime::from_tick`): an open cue when text
  appears, the closed cue when it changes. A cue spanning segment boundaries is written into each
  segment it covers. A re-point lands on one tick: the old source's cue ends at tick T and the new
  source's cue may start at T. A source without a caption store yields no cues.
- **Follow-ups:** LL-HLS WebVTT (fMP4 parts), CEA-608 in A53 SEI for TS/RTMP, DVB subtitles;
  the Outputs editor and matrix tab (F3). The patch API plane, live re-patch and persistence
  landed in F2 (§12.8).

### 12.4 The cheapest path per crosspoint

For every crosspoint the engine computes a path; the plan shows it, and `GET /patch` reports it per slot.

| Path | When | Cost |
| --- | --- | --- |
| **P0 passthrough** | a direct source's compressed video matches the slot (all of §12.5's match rules) | 0 decode, 0 encode, 0 session; one demux shared with the decoder |
| **P1 shared encode** | an encoded bus with key (picture, format, codec settings) exists | +0 encoders (ADR-0108) |
| **P2 shared decode + encode** | the picture is identity at the slot's format (size, rate, scan, colour equal; fit irrelevant) | the source's one decode (+ resize if it must grow), + 1 encode |
| **P3 shared decode + convert + encode** | anything else | + 1 convert per distinct (picture, format), + 1 encode |

- **One demux, one decode per source.** The ingest thread gains a compressed tap: each demuxed
  video packet is `try_send` into a bounded per-source ring (drop-oldest, 64 AUs) only while a
  passthrough consumer exists. Decode happens only while a non-passthrough consumer exists (a
  passthrough-only source never decodes: ADR-0030 §3's lazy facets), at the supremum of the sizes
  its consumers need, never above native (invariant #6; NVDEC resize when available).
- **One convert per (picture, format).** A convert is an aux canvas (ADR-0108 §2.2) at the output's
  format: scale, fit (contain, cover with anchor, fill), colour convert, scan, frame-rate latch. On
  the compositor path the order is invariant #8's and never changes. **Gate:** a colour convert
  needs the source's true colour, and ingest today retags every tile to the canvas colour without
  converting (#310). Until #310 lands, for a direct source a slot whose `color` differs from the
  **source's true colour** (its stream tags, read at ingest) is refused `slot-format-unsupported`;
  when they are equal the samples are copied unconverted and tagged with the slot's colour, which is
  then correct. A layout or bus picture is a canvas, so its slots must equal the canvas colour.
  Interlaced slots: `Nv12Image` is progressive (ingest deinterlaces, `crates/multiview-cli/src/routing_aux.rs:319-320`),
  so an interlaced slot is encoded as interlaced-coded progressive frames at field rate/2 in v1
  (the encoder's field flags), and a native interlaced picture path is out of scope.
- **One encode per (picture, format, codec settings).** ADR-0108's key `(picture bus, settings)`
  becomes `(picture bus, format, settings)`. Two outputs with the same format and settings share an
  encode (P1) even when one of them is passthrough-eligible elsewhere.

**The operator's example**, with "ABC News" arriving as H.264 1080 24 fps:

| Output | Slot | Path | Work |
| --- | --- | --- | --- |
| A: H.264 1080 24 | video[0] ← abc-news | P0 | demux only |
| B: HEVC 1080 24 | video[0] ← abc-news | P2 | the one decode of abc-news, one HEVC encode |
| C: 1080x1920 24, cover centre, H.264 | video[0] ← abc-news | P3 | the same decode, one crop/scale convert, one H.264 encode |

Totals: 1 demux, 1 decode, 1 convert, 2 encodes. If a fourth output D equals C's format and
settings, D is P1 (+0).

**As built in slice B (#342, part B1, boot path).** A base (Program) rendition key is
(codec, width, height, bit rate, fit). Outputs with equal format and slot-0 settings share one
encoder (P1); others get their own. Every distinct base key counts against
`MAX_VIDEO_RENDITIONS_PER_PROGRAM` (8) at config validation. A format whose size equals the
canvas's is the canvas key, whatever its fit (identity: the zero-copy path is unchanged).

For each distinct non-canvas base format there is **one `format-convert` thread** (normal priority,
`catch_unwind`, a failed flag; `crates/multiview-cli/src/format_convert.rs`). Right after the bake,
the bake consumer hands it the baked canvas with `try_send` on a bounded channel of capacity 2:
when the channel is full the tick is dropped and counted, and the consumer never blocks. The thread
converts with `fit_rects` + `blit_region` (integer, even-aligned, 2×2 box) into a bounded ring of 4
buffers, keeps the canvas colour tag, and publishes `(tick, picture)` into a wait-free `SwapCell`.
A base worker at that format never converts and never fails on a convert. Each tick it encodes the
newest published picture, or a black picture at the format until the first one arrives. **A
converted base output therefore lags the Program by up to one tick**, the same newest-frame rule as
the aux path. A slow or wedged convert thread freezes (or blacks) only its own outputs; the clock,
the bake consumer, Program and every other output are untouched (chaos test
`a_wedged_convert_thread_never_moves_the_clock_or_another_output`). There is one convert per
(Program, format) by construction. Encode coupling between base keys through the consumer's
bounded `offer_within` is as before (outputs on different codecs already had it).

Routed feeds: `AuxFeed` is keyed (picture bus, feed format). The aux thread composes a source/PVW
tile directly at the output's format with its fit, and a tile already at the format passes as the
same `Arc`. The feed format is `None` only when the output is canvas-sized *with the default fit*,
so a canvas-sized cover/fill/anchored output gets its fit for a routed source. Program/Clean on a
dynamic key at a non-canvas format are converted on that key's worker (repeating its last picture,
or black, never erroring). Dynamic keys stay (bus, settings index); the settings index is the
output's base key, so it already names (format, codec settings), and the encoded bus is keyed
(picture, format, settings). The published `live_keys` and the take plan name the feed
(`src:cam@1080x1920/Cover/Center`), so a take at another format reports +1 encoder. The feed set
is bounded by the dynamic-key caps (live keys + opens ≤ `max_encoders`) plus one per pending take.
A formatted output falls back to its own base key (Program at its format).

### 12.5 Passthrough and invariant #1

**Match rules** (all required; any miss means P1-P3): a constant frame rate (every source DTS
delta exactly one frame period over the last 10 s); codec equal; profile on the codec's explicit
decoder-compatibility ladder at or below the slot's (Extended, scalable, multiview and other
profiles off the ladder never match; plain Baseline only into a Baseline slot) and level within the
slot's settings; coded size equal to the slot's; frame rate exactly equal (as a rational) to the
output's; scan equal; all four colour tags equal (primaries, transfer, matrix, range; untagged is
not equal); bit depth and chroma equal; the source's measured GOP not longer than the medium allows
(HLS: a segment boundary must find an IDR within `segment_ms`); bitrate (measured, 10 s window)
at or below the slot's ceiling; B-frames only where the medium allows them (not WebRTC); strict
RAPs available (IDR with in-band parameter sets: `idr::is_self_contained_idr`; an open-GOP CRA,
intra-refresh or recovery-point stream does not match).

**The passthrough clock.** A passthrough slot runs on its output's clock (Program's clock at
Program's rate; else its own, §12.6). The compressed tap fills a **jitter buffer** of AUs (bounded:
3 ticks of target depth, 8 ticks maximum; drop-oldest). On every tick the clock does exactly one of:

1. emit the queued AU whose rebased DTS equals this tick (below);
2. emit the **bridge** AU for this tick (below).

**Timestamps: an offset rebase, never `pts = f(tick)` per AU** (ADR-0030 §4's rule, kept). For each
passthrough run the clock fixes one integer `offset` (in the output's time base) so that the run's
first AU, a strict IDR, gets `dts' = T`, the tick of the move. Every later AU gets
`dts' = source_dts + offset` and `pts' = source_pts + offset`, in exact integer arithmetic after
converting the source time base to the output's (invariant #3); raw deltas and the B-frame reorder
offset `pts − dts` pass through unchanged. The match rules require a constant frame rate equal to the
output's, so in steady state each AU's DTS advances by exactly one tick and the clock emits exactly
one AU per tick, B-frames or not (decode order advances one AU per frame period; only presentation
order is reordered). The offset changes **only at a strict source IDR** (a new run: after a bridge,
or a drift correction below), which is where ADR-0030 allows a rebase. A source DTS that is not on
the run's grid (a dropped frame, a timestamp jump, a VFR source) does not get a clamp-fixed stamp:
that tick has no matching AU, which is a stall, handled below. The monotonic clamp of
`RestampAccumulator` stays only as the last guard against a malformed source (a clamp event ends the
run and bridges).

It never waits on the tap. The demuxer (on the ingest thread) is only ever the **writer** of the
bounded drop-oldest ring; the clock is its only reader; the demuxer never touches the muxer.

**A bridge always exists before the slot is passthrough (tick 0 included).** A slot never starts
in passthrough and is never moved into it without a baked slate:
- every encoded output slot has, from the moment its output starts, a **format slate**: black and
  silence baked once, off the clock, at the slot's own format and codec settings (a short static
  encode at output start, then no session). An output's sink does not start until its format
  slates exist. Before any source packet has arrived (a cold start, a restart with a persisted
  passthrough patch, a source with no extradata yet), the slot's ticks are emitted from its current
  encoded path (Program, the picture bridge) or, when none is admitted, from the format slate
  restamped from the tick counter;
- a slot becomes passthrough only by a move at a strict source IDR (takes, below), and only after
  the **matched slate** (ADR-0030 GP-4, baked off the clock from the source's probed parameter
  sets) is ready. Until it is ready the slot stays on its encoded path. A failed bake leaves the
  slot on its encoded path and the readback says why;
- so on every tick the clock has either a queued AU or a ready bridge AU.

**Cadence drift.** Source and output clocks are nominally equal but drift (tens of ppm; a
broadcast source vs our monotonic clock). The buffer depth (arrival time versus the AU's rebased
DTS) is tracked; when it leaves `[1, 5]` ticks the clock corrects **only at the next source IDR**,
by starting a new run there with a new offset:
- too deep (the source runs fast; more than 5 ticks queued): the decision is taken when an IDR
  enters the queue, while the AU before it is still queued (the depth is above 1): drop that AU (a non-reference or the final reference of a closed GOP;
  nothing after the IDR depends on it) and start the new run so that the **IDR takes the dropped
  AU's tick** (the offset decreases by one frame period). No tick is skipped: the AU count emitted
  equals the tick count, every rebased DTS stays on the grid, and the queue shrinks by one;
- too shallow (the source runs slow; below 1 tick queued): when the next AU due is an IDR, emit on
  this tick one synthesised **repeat AU** instead and the IDR on the next tick: a non-reference picture with every macroblock/CTU skipped
  (H.264 P_Skip, HEVC skip CUs), built once per parameter-set generation, with frame_num/POC valid
  there because the IDR that follows resets both; the IDR's run starts on the next tick (the offset
  increases by one frame period). A B-frame source cannot take a repeat AU safely; for it an underrun
  goes to the bridge.
- In both cases exactly one AU is emitted on every tick; the correction is one frame period per IDR
  at most.
At 50 ppm the correction is one frame every 11 minutes at 30 fps.

**Stall, parameter change, non-strict RAP.** The clock switches the slot to the **bridge at the
same tick** (it never emits a hole):
- the **slate bridge**: the pre-baked, parameter-matched, IDR-led slate of ADR-0030 GP-4
  (`BakedSlate`), built from the source's parameter sets when passthrough starts, looped at the
  output clock; zero sessions; available at once;
- the **picture bridge** (preferred when admitted): the source decoded, converted and encoded at
  the slot's format (P2/P3), so the viewer sees the source's last-good frame (held by the tile
  store) instead of a slate. It is opened when passthrough begins if `bridge = "warm"` (costs a
  session) or on demand when the first fault happens (`bridge = "on-demand"`, the default: slate
  first, picture bridge at its first IDR once open).
- A move between slate, picture bridge and passthrough happens only at an IDR of the destination
  with in-band parameter sets (ADR-0108 §4.2 move gate).
- **Return to passthrough** (ticks of that output's clock): after a stall, at the first strict
  source IDR after **30** consecutive on-time ticks; after a parameter change, at the first strict
  source IDR after **300** consecutive ticks with the new parameters unchanged, and only if they
  still match the slot and a matched slate has been re-baked for them (else the slot stays on the
  picture bridge, which is now its path, P2/P3, and the readback says why).
- **Who pays for a bridge.** An on-demand picture bridge is an encoder session charged to the
  principal whose take patched that slot (§12.8 admission). If that principal is at its cap, or the
  pool is full, the slot stays on the slate bridge (0 sessions) and the readback says
  "bridging on slate: no encoder session".

**Takes.**
- **Into passthrough** at tick T: the take is frame-accurate onto the **picture bridge** (an
  ordinary ADR-0108 move at an IDR), then the slot moves bridge → passthrough at the next source
  IDR; that second move is invisible (same picture). When no session can be admitted for the
  bridge, the plan says "lands at the next source keyframe (up to N s)" and the take moves at the
  first strict source IDR at or after T.
- **Out of passthrough**: a clean cut onto the destination's encoded bus at its IDR (forced within
  the per-bus floor), exactly ADR-0108 decision 3.
- **Program on a passthrough-capable output** is not passthrough (a bus is a picture).

**Muxing rules at every move** (passthrough ↔ encoded, slate ↔ picture bridge ↔ passthrough).
Every path of a slot emits on the same output tick grid: encoders stamp from the tick counter
(ADR-0108 §4.2), slates are restamped from it, and a passthrough run's offset puts its first IDR on
the move tick and changes only at a later IDR. So no move is a timestamp jump: PTS/DTS advance one
tick across it, and one persistent muxer per output keeps TS continuity counters and generates a
continuous PCR from those timestamps. The rule then depends only on the parameter sets:

- **equal in-band parameter sets** (and the same codec, size, format): no playlist tag, no new init,
  TS continuity counters and PCR continue;
- **different parameter sets**: HLS (TS segments) writes `EXT-X-DISCONTINUITY` before the segment
  that starts at the move IDR (the segmenter starts a segment there, `start_segment`,
  `crates/multiview-output/src/sink.rs:2994`; the playlist marks it as
  `crates/multiview-output/src/hls/live.rs:176` does for a new map) and increments
  `EXT-X-DISCONTINUITY-SEQUENCE`; LL-HLS/fMP4 also writes a new `EXT-X-MAP`; TS (SRT, RIST, HLS
  segments) carries the new sets in band at the IDR and sets the adaptation-field
  `discontinuity_indicator` on that packet; FLV sends a new AVC/HEVC sequence header; MoQ starts a
  new group with an updated catalog; WebRTC carries the sets in band;
- a move that **would** jump the timeline (impossible by construction above; a defect) is treated as
  different parameter sets, so a player is always told.

(ADR-0108's slice-1 behaviour of refusing parameter-set changes on non-TS outputs ends, per medium,
once that muxer writes its rule.)

**As built in slice D, part D1 (#344).** The core is pure Rust and always compiled:
`crates/multiview-output/src/passthrough/` (`tap.rs`, `match_rules.rs`, `clock.rs`) and
`crates/multiview-ffmpeg/src/h264_repeat.rs`. Differences from the text above:
- *The tap.* `CompressedTap` gives each consumer (8 at most) its own bounded
  `sync_channel` of 64 AUs. The writer only `try_send`s and the clock only `try_recv`s. A full
  channel drops the **newest** AU for that consumer only, and the drop is counted. That happens
  when the consumer's clock is dead or wedged, and also for a live clock when a demux burst puts
  more than 64 unread AUs in its channel between two of its ticks (a clock takes at most 16 per
  tick). The drop-oldest bound is the clock's jitter buffer (8 AUs), where ordinary jitter is
  absorbed. Any AU loss is a DTS gap for that clock: a stall at the missing AU's tick, so the slot
  bridges and returns after 30 on-time ticks; it never emits a picture that references a lost one.
  The writer never blocks: it `try_lock`s its sender list (held only by `subscribe`, which builds
  its channel first) and drops the AU, counted as `contended`, when it is held; a reader's `Drop`
  never locks (the writer prunes disconnected senders). An AU over `MAX_AU_BYTES` (8 MiB) is
  dropped and counted, at the tap and in the clock.
- *Timestamps.* Conversion to ticks is relative to a per-stream epoch (the first AU's DTS,
  re-anchored after a malformed AU, a time-base change or a DTS off the epoch's grid), so an
  absolute source DTS need not be a whole number of frame periods. All offset arithmetic is
  checked; an overflow, or a converted magnitude above 2^62 ticks, is `malformed`.
- *Presentation delay.* After a run with B-frames the bridge carries one constant presentation
  delay (`pts = tick + d`, `d = max(0, max emitted PTS + 1 - t)`), so a bridge picture never
  presents at or before a picture already emitted; a new run adds the smallest constant delay that
  puts its IDR after everything emitted (at most 8 ticks, else the slot stays bridged with
  `presentation-delay` until the output signals a discontinuity and the timeline is reset).
- *Start of a run.* The first IDR of a run gets `dts' = max(tick, arrival tick + 3)`, so it waits
  `TARGET_DEPTH` ticks in the buffer (the bridge fills those ticks) and the run starts with
  3 ticks of depth.
- *Too deep with B-frames.* The drop set is the decode-order suffix before the IDR. It starts at
  the queued AU with the highest PTS among the AUs after the previous IDR. For IBBP that is the
  last P and the B after it. For a P-only source it is the AU before the IDR. The IDR and
  everything after it shift back by the size of the drop set. This is applied only if every AU
  kept before the IDR presents before the IDR's new PTS; otherwise it waits for the next IDR.
- *Repeat AU.* H.264 only. HEVC has no repeat AU yet, so an HEVC underrun stalls and bridges.
  The H.264 repeat sets `num_ref_idx_l0_active` to 1, so it copies `RefPicList0[0]`. That is the
  previous picture only when the previous picture is a short-term reference marked by the sliding
  window, so it returns `None` (and the clock does not correct) after a non-reference picture,
  adaptive reference marking (any MMCO), or a long-term IDR, and also for POC type 1, MBAFF, FMO,
  separate colour planes and intra-only profiles. Its parsing is bounded (parameter sets up to
  4 KiB, a 4 KiB slice-header prefix, at most 1024 NALs).
- *Return after a stall that hid a parameter change.* An IDR whose parameter generation differs
  from the previous run's always needs the 300-tick parameter-change wait.

**As built in slice D, part D2a (#344).** The engine-side pieces under
`crates/multiview-cli/src/` (all behind `ffmpeg`), with no router decision yet:
- *Tap at ingest* (`passthrough_tap.rs`). Every config source's `IngestPlan`
  carries one `SourceTap`. It is registered in a process-wide wait-free registry:
  a `SwapCell` holding an immutable map, so `lookup` is one load, and it is
  forgotten on source removal. The demux reader closure in `open_and_stream`
  hands each video packet to a per-connection `TapWriter`:
  - With no consumer, that costs one atomic load per packet: no copy, no
    clock read and no classification (test).
  - With a consumer, the bytes are copied once into an `Arc<[u8]>`. A
    length-prefixed packet is re-framed as Annex B in that same copy, so every
    `TapAu` is Annex B and a reconnect cannot change framing under a reader.
    `idr::annex_b_size` computes the re-framed size before anything is
    allocated, with checked arithmetic and a 1024-NAL budget. A result over
    `MAX_AU_BYTES` is counted as oversize at once; a malformed prefix is
    counted separately. `to_annex_b` then writes into a single `Arc<[u8]>` of
    the exact size (review R1-A-2).
  - For an H.264 source, the writer caches the connection's SPS/PPS by id,
    at most 32 of each. The cache is filled from every set in the avcC or
    Annex-B extradata, then from every in-band SPS/PPS of every AU, IDR or not
    (review R2-M-3).
    - A set whose id is reused with different bytes bumps `params_gen` before
      that AU is offered.
    - A set whose id cannot be read invalidates the whole cache, so a stale
      set is never inserted.
    - An IDR that carries neither set gets exactly the PPS its first slice
      names, plus that PPS's SPS, inserted after a leading AUD and before
      classification (review R2-M-4).
    - When that PPS or its SPS is unknown, the IDR stays incomplete: it is not
      strict, so no run starts on it. It is counted as `unresolved_sets`.
    - An MP4/avc1 source, whose sets live only in extradata, therefore yields
      strict IDRs. A reconnect starts from its own extradata (review R1-M-1).
  - The 1024-NAL budget also holds for Annex-B packets (`annex_b_nal_count`:
    no allocation, early exit), and it counts the two NALs an insertion adds.
    `scan_parameter_sets` streams the NALs and returns `Rejected` past the
    budget, so the demux thread never collects an unbounded list
    (review R2-A-3).
  - Extradata over 64 KiB (`multiview_ffmpeg::MAX_FACTS_EXTRADATA`, checked on
    the length) is never copied. That connection gets no writer, so
    passthrough is off for it, and the refusal is counted as
    `refused_extradata`. A configuration is never truncated (review R1-A-1).
  - Each `TapAu` is classified: `strict_idr` through `idr::is_self_contained_idr`
    and `reference` through `idr::h264_is_reference` (`nal_ref_idc`).
    `arrival_ns` comes from the run's monotonic `TimeSource`.
  - It is then `offer`ed (D1: never blocks).
  - `params_gen` is per source and bumps on every (re)connect (a reconnect is
    a parameter change) and on any keyframe whose sets differ from the last
    ones (a rejected scan also counts as a change).
  - `SourceTraits` are published per connection with a connection generation.
    The codec comes from libav. Profile, `constraint_flags` (the SPS byte after
    `profile_idc`), level, depth, chroma and scan come from the SPS (avcC or
    Annex-B extradata). When there is no extradata SPS, they are refreshed from
    the first in-band SPS. The size, the four colour tags (unspecified =
    untagged) and the declared rate come from the stream parameters, read
    through a new safe `multiview_ffmpeg::video_stream_facts`.
  - Packets are skipped (and counted) before a run seeds or when they carry
    no timestamp.
- *`PassthroughLive`* (`passthrough_live.rs`) is a `LiveEncoder`. Each `encode`
  ignores the canvas and returns exactly one packet for the tick, stamped
  `dts = tick`. That packet is one of:
  - the source AU: its bytes unchanged, `pts = tick + source reorder + the
    clock's bounded delay`;
  - an H.264 repeat AU. There is one `RepeatAuBuilder` per `params_gen`,
    primed from that generation's strict-IDR SPS/PPS as the key drains the
    AUs, because the AU a repeat follows is usually a P without sets. A new
    generation drops the builder (review R1-M-2);
  - the **format slate**: one closed black GOP, baked once by `bake_slate`
    with `VideoRenditionEncoder` at the slot's `EncodeConfig`. The encoder is
    dropped right after, so no session is held. The slate is always entered at
    its IDR.

  The other `LiveEncoder` contracts:
  - `move_gate` passes only a run-start strict IDR or a slate IDR. The worker
    records their DTS in a lock-free ring before the packet leaves it.
  - A mid-run source IDR keeps `AV_PKT_FLAG_KEY`, so HLS can cut a segment
    there, but it is not a move point.
  - `parameter_sets` scans every keyframe.
  - Status is an `Arc<PassthroughStatus>` of atomics: state, reason code,
    delay in ticks, AU / repeat / slate / run / stall / parameter-change /
    drift-drop counters.
- *Exact watermark.* `VideoEncodeWorker::reorder_bound` gains
  `ReorderBound::DtsIsTick`. The worker publishes `floor_ns(max emitted DTS + 1)`,
  derived from DTS and never from PTS. That bound is exact because every packet's
  DTS is its tick and ticks strictly increase. So a passthrough key closes its
  windows even with B-frames, and the bound is never too high (test against
  every later packet).
- *Dispatcher (behaviour change).* The steady-state loop that tracks the
  current key's sets now signals exactly one `mark_config_change` on an
  `inband_ok` output when a keyframe of the current key carries sets that differ
  from the ones the output carries. A rejected scan leaves the output's sets
  unknown, so both it and the next keyframe with sets count as changes. Before,
  such a keyframe was only recorded. Ordinary encoders' sets never change, so they
  never trigger it (test). Out-of-band outputs still only record.

Deviations from the D2 spec:
- `PassthroughLive::new` takes a baked `FormatSlate` rather than baking itself.
  `bake_slate` is the routing-open-thread step the D2b opener calls, which keeps
  the key testable without an encoder.
- Tap AUs are Annex B (re-framed at the copy). The spec did not say. This makes
  the bytes directly muxable to TS and keeps the framing stable across
  reconnects.
- The slot gate's `matches` is "every generation" until D2b supplies the router's
  match verdict (`set_matching`). `matched_slate_ready` is always true because
  the format slate exists from open.
- `PassthroughStatus::delay_ticks` is the clock's emission depth (an
  approximation of source-time delay). D2b's audio may refine it.

Deferred to D2b: the router's P0 decision and eligibility, the passthrough opener
(`MAX_PASSTHROUGH_KEYS`, no encoder-cap charge), fault handling with the
on-demand picture bridge, return-to-P0 moves, the readback and plan `path`/`passthrough`
fields, audio by source time, `/metrics` counters, and the `ffmpeg`
end-to-end test (all but the last landed in D2b, below).

**As built in slice D, part D2b (#344).** The router's P0 decision, in
`crates/multiview-cli/src/output_routing_passthrough.rs` (behind `ffmpeg`):
- *Eligibility* (`PassEligibility`, decided once per run in the pipeline): an
  HLS output with TS segments whose slot-0 codec is H.264 or HEVC (HEVC has
  no repeat AU: an underrun goes to the slate). The slot is the output's own
  format (canvas or `[outputs.format]`), the run cadence, the canvas colour
  (all four tags, untagged never matches), 8-bit 4:2:0 progressive, the
  slot-0 bit rate as the ceiling, High 5.1 / Main 5.1 as the profile and
  level ceilings, and `segment_ms` (default 2 s) in ticks as the longest
  GOP. Every other output is `passthrough-not-supported-on-medium` (LL-HLS,
  SRT, RIST, RTMP, file, WebRTC, NDI, MoQ: one follow-up per medium).
- *Candidate.* When an eligible output settles on `{source}` (the take
  lands exactly as before on the encoded source key, the picture bridge)
  and the source's declared traits pass `evaluate_traits` (the static half
  of `evaluate`, split out so plan and engine share it), the router sends a
  passthrough open to the same `routing-open` thread. The opener subscribes
  the source's tap, bakes the format slate with the output's own rendition
  `EncodeConfig` (`bake_slate`; the encoder is dropped, no session is held)
  and returns the key with its status. A failed bake (for example no H.264
  encoder in the linked FFmpeg) leaves the output on its encoded path with
  `passthrough: {state: unavailable, reason: "slate-bake-failed: …"}` and is
  not retried until the next take. Candidates hold no encoder session and
  are not counted against `max_encoders` or a principal's encoder cap; they
  have their own caps: `MAX_PASSTHROUGH_KEYS` = 8 overall and
  `MAX_PASSTHROUGH_KEYS_PER_PRINCIPAL` = 4 per patching principal (a
  candidate counts from creation, so opens and retries are bounded too). A
  candidate metering `PASS_METER_LIMIT_TICKS` (900) without ever matching
  is reclaimed: its key closes, its tap is unsubscribed and it reads
  `unavailable / no-match: <miss>` until the next take. The key shares the dispatcher's eight
  dynamic slots with live encoders; no slot means a retry 30 ticks later.
- *Metering on the key.* The key meters its own tap (`StreamMeter` fed by
  every drained AU) and re-runs the shared evaluator at most every 5 ticks
  on its own worker; the verdict is an atomic on `PassthroughStatus`. The
  meter is per parameter generation (a new one, a reconnect included,
  measures from scratch). For a generation that already matched, the
  constant-frame-rate rule is relaxed as an input of the evaluator
  (`evaluate_relaxed(.., relax_cfr)`: a stall leaves a DTS gap in the 10 s
  window; the clock's 30 / 300 on-time ticks decide the return); every
  other rule (traits, history, GOP, strict RAPs, bitrate, B-frames) runs on
  every evaluation in the same window. A verdict that fails while a run is
  on air ends the run onto the slate on that tick (reason
  `parameters-no-longer-match`) and the key stays off runs until it matches
  again, so the router's ordinary bridge and return follow.
- *Move in.* A key's run start is its only move point
  (`with_slate_move_points(false)`: a slate IDR is not one). A key starts no
  run until the router allows it (`allow_runs_from`): when the verdict
  passes, the router asks the dispatcher for an ordinary unforced
  `rebind_video` onto the key at `tick + 1` (window budget: the slot's
  longest GOP + target depth + 3), then re-arms the key (`request_rearm`) and
  allows runs from that tick, so the run-start strict IDR is the cut. The
  encoded key then has no subscriber and lingers out (`LINGER_TICKS`) and
  closes: 0 encoder sessions for that output. A refused or superseded move
  drops the key's run and retries after 30 ticks.
- *Faults.* While an output reads the key and the key emits its slate (a
  stall, a parameter change, a non-strict RAP; the slate is entered on the
  same tick by D1/D2a), the router brings in the on-demand picture bridge:
  the encoded source key, reused when it still lingers, else opened like a
  take and charged to the principal whose take patched the output
  (`OutputState::principal`, set by a single take and by a set member
  alike). Reusing a lingering key of another principal is an adoption:
  only within the patching principal's cap (the canonical accounting: live
  keys, opens in flight and its sets' unissued reservations), and the key
  is re-attributed;
  a key another output reads is shared at +0. Its cut is forced; on a key nobody reads yet
  the IDR skips the force floor (as a take's warm-up). At the cap (or a full
  open queue) the output stays on the key's slate with
  `passthrough: {state: slate, reason: "bridging on slate: no encoder
  session"}`, and the key returns by itself when the source does. Once on
  the bridge the key is held off runs; when its probe shows 30 on-time ticks
  (300 when the run's parameter generation changed) and it still matches,
  the router moves back exactly as for the first move in. A parameter set
  change at a move is the dispatcher's ordinary decision (HLS
  `EXT-X-DISCONTINUITY`, TS `tables_version`).
- *Live format reset.* Eligibility and the slate are the boot slot's, so
  a landed live reset turns P0 off for that output for the rest of the run
  (router and plan share the flag): its candidate ends, the plan says
  `passthrough-not-supported-on-medium`. Re-evaluating eligibility at the
  reset's settings is a follow-up.
- *Move out.* Any other take (an atomic set member included) is an
  ordinary move away; the candidate ends
  and its key closes as soon as no output reads or moves to it (no
  linger: it costs no session). Closing the key reaps its worker, which
  drops its tap reader: the tap is unsubscribed. A key whose worker ends,
  wedges (`WEDGED_ENCODER_TICKS`) or drops an event is closed like a live
  key; its outputs fall back to Program through the dispatcher.
- *Readback and plan.* `OutputRouteView.path` is `"P0"` while the output
  reads its key, and `passthrough: {state, reason}` (`opening`, `metering`,
  `moving`, `passthrough`, `slate`, `bridging`, `returning`, `unavailable`).
  `GET /patch` slots carry `path: P0` and `passthrough`; `/patch/plan` is P0
  with `new_encoders: 0, converts: 0` when the static predicate passes and
  the output's live candidate on that source has passed its meter; else the
  normal path with `passthrough: <first miss>` (a source with no candidate
  yet: `not-enough-history`). Reasons are rule names or bridge reasons,
  never a source id; redaction rules are unchanged.
- *Audio by source time.* The key publishes the exact source-time delay of
  the emitted AU (its own `arrival_ns` versus the tick, a repeat keeps the
  last AU's; D2a used the clock's depth). An output on its passthrough key
  with `follow` audio reads its source's PCM `d` ticks back (`d` clamped
  to 0..=8) from a bounded, sample-indexed FIFO in `routing_audio`: output
  frame `n` is source frame `n − lag`, `lag` = `d` ticks in frames
  (rational at the run cadence, rounded), so the PCM is contiguous at a
  constant `d` (1601/1602-frame ticks at 30000/1001 included). `lag` moves
  only on the 1024-sample AAC grid, by at most one AAC frame per grid
  boundary: a step repeats or skips at most 1024 frames there, counted as
  `source_delay_steps` (no crossfade).
- *Counters.* `RoutingSnapshot.passthrough`: keys live, AUs, repeats,
  drift drops, stalls, slate ticks, bridges, refused bridges, moves in,
  open failures; `GET /routing` `buses.passthrough` (whole-system principals
  only).
- *Isolation.* The router never reads a tap: the key's worker drains it
  with `try_recv`; opens are `try_send` to the bounded open queue; the
  status is atomics; the key is offered with `offer` (full = dropped,
  `GapFill` emits the missed ticks). Chaos test: a tap that never sends
  never moves the output onto P0, bounds the router's tick and leaves
  Program's one packet per tick unchanged, with the slowest router tick
  under half the tick period. The router tests assert one packet per
  delivered window and DTS + 1 per window on the P0 output and on Program
  across take in, metering, the move onto P0, stall, bridge, return,
  parameter change, cap/slate, a failing verdict, take out, set take, bake
  failure and live reset; a wedged open never delays the router.
- *Limitation (issue #456): a wedged key's own output.* A passthrough key
  whose worker wedges is closed at `WEDGED_ENCODER_TICKS` like any live
  key (the pre-existing ADR-0108 rule, unchanged in this slice): Program
  and every other output keep one packet per tick, but the wedged key's own
  output has one gap of at most `WEDGED_ENCODER_TICKS` + a few ticks,
  signalled to its muxer as a loss, and resumes on Program. So continuity
  across every transition does NOT hold for that one case.
- *End to end of the key and mux path*
  (`hls_p0_end_to_end_dts_is_one_tick_and_aus_are_the_source_bytes`): a
  libx264 TS fixture made by the ffmpeg CLI, demuxed by libav into the real
  tap writer, through a real key (its own matcher, a stall and a return),
  its packets muxed directly by the real live TS HLS segment sink;
  `ffprobe` on the listed segments shows every video DTS delta equal to one
  tick (3003 at 29.97), the passthrough AUs are the source AUs byte for
  byte, and the emitted sequence decodes. It does not run the router or the
  dispatcher (no take, no move, no mux discontinuity at a move): those are
  covered by the deterministic router tests with fake encoders, and the
  real-pipeline acceptance is the mda001 procedure. Without a libx264 in
  the linked FFmpeg (CI's LGPL image) the slate bake fails as documented
  and the mux check runs on a stand-in slate from the fixture.

Deviations from the D2 spec:
- The router does not compute the match verdict itself: the key meters its
  own tap on its worker (the router never touches the tap), and the router
  reads the verdict atomically. The static half of the same predicate runs
  in the router before a candidate opens and in the plan.
- The slate is not a move point on router keys; only a run start is. The
  router controls when a run may start, so a move always cuts at a fresh
  strict IDR and never before the slate is baked (the key does not exist
  before).
- Return is decided by the router from the key's probe (`stable_ticks`)
  plus the run's parameter generation, because the key is held off runs
  while the output is away (a run nobody reads is not a move point).

Deferred: `bridge = "warm"` (on demand only), P0 on media other than TS
HLS, the matched slate (GP-4, the format slate is used), P0 after a live
format reset, `/metrics` Prometheus lines (the counters are on the routing
readback). An atomic set member lands on the encoded key; a candidate
follows when it settles.

**Audio with passthrough video.** Audio is always decoded and re-encoded on the global AAC grid
(ADR-0108 §5.2). For lip sync, the audio of a passthrough slot is read at the source time of the
video AU emitted on the tick (the tap carries each AU's source PTS on the ingest timeline,
invariant #3), so the jitter-buffer delay is applied to audio as well (bounded by 8 ticks).

### 12.6 Per-output clocks (amends ADR-0030)

- An output whose `fps` equals Program's stays on Program's clock and tick counter (§2.2, unchanged).
- Any other output gets an **output clock** of its own: an `EngineRuntime`-style degenerate clock
  (no compositor) on the same shared monotonic `TimeSource`, with its own tick counter. Its first
  tick is aligned to the next Program tick boundary; PTS = its own tick index in `1/fps`.
- Its pictures come from stores: the source's `TileStore`, a layout canvas's `layout:<id>` store
  and `bus:program` / `bus:preview` (ADR-0108 §3). The conversion is the **latch**: tick t reads
  `read_at(t.time)`, nearest-not-after, whole frames (frame-sync behaviour; 30→25 drops one frame
  in six, 25→30 repeats one in five). No blending in v1.
- **Program at another rate.** Program's cut lands on exactly one output frame (the first output
  tick at or after Program's cut time). A dissolve is seen as the dissolve frames Program composed,
  latched. A take on such an output is frame-accurate on that output's grid: it applies at its tick
  and moves at an IDR of its encoder.
- **A/V sync.** Audio for the output is built per output tick from the global sample counter
  (`SampleClock::total_at(time)`), on the AAC grid, so audio is continuous and exact. The video
  latch error against audio is at most one source frame plus one output tick; measured and
  bounded in tests (§12.10).
- **Isolation.** A per-output clock is an OS thread, never on the runtime that hosts Program's
  clock (the clock-thread work of #311 / PR #332 is reused). It never takes a lock Program holds;
  its stores are read wait-free.

**As built in slice C (#343).** `[outputs.format] fps` may differ from the canvas on a
converting kind (`hls`, `ll_hls`, `srt`, `rist`, `rtmp`) when it is an output rate (`num/den`,
`den` 1 or 1001, 4..=120 fps: the dispatcher assembles one A/V window per output tick and needs a
tick of at most 250 ms). `[routing] max_output_clocks` (default 2, max 8) bounds the distinct
non-Program rates (more is refused `capacity:`); at least one packet output stays at Program's
rate; a persisted `[[routing.output]]` row feeding a non-Program bus to a rate output is refused
`slot-format-unsupported:`. Outputs at Program's rate are untouched. A rate output leaves the
Program egress and runs in a rate lane (`crates/multiview-cli/src/output_lanes.rs`):
- Program's bake consumer publishes each baked canvas (substituted ticks included) into a
  `ProgramLatch` (wait-free, 8 entries, drop-oldest) only when a rate lane exists; zero work otherwise.
- Per distinct rate one output clock thread (`clock-out-<fps>`, ADR-0109 absolute-deadline pacing,
  same `TimeSource`, seeded with Program's seed, so output tick 0 is Program tick 0). Tick k is due
  at `seed + k/fps + LATCH_DELAY` (100 ms, so the Program frame for `k/fps` is baked); its PTS is
  `k`, the delay never enters a stamp. It latches nearest-not-after and offers the frame
  non-blocking to each output's encode worker (full = dropped + counted; the worker gap-fills,
  a gap beyond 2 s of ticks fails that output alone). Late by more than 8 ticks, it skips to the
  tick due now (counted). Before the first Program frame it offers black at the output format.
- Per output: encode worker (format convert + gap fill, encoder at the output rate), its own
  dispatcher, delivery and sink thread. Audio deviates from the text above in mechanism, not in
  result: the lane carries Program's AAC packets themselves (already on the global sample counter
  and 1024 grid), fanned out by a bounded `try_send` per lane from Program's audio worker, and
  released to the lane dispatcher at most 4 output ticks ahead of its video. No extra encode.
- A rate output is listed by the routing API but `routable: false`: a take answers `unroutable`.
  Subtitle slots (slice F, #345) are sampled at Program's cadence and are refused on a rate output
  (`slot-format-unsupported:`) until a follow-up carries them.
  A `cast` output (ADR-0111) at another rate is refused the same way (it is gated by the control
  plane and has no rate lane yet).
- A wedged or panicking lane clock, encoder, consumer or sink ends only its outputs and becomes a
  run-report line; Program and other outputs never wait on it. At run end the lanes run until they
  pass Program's last frame (at most 2 s), stop, and are joined with bounded graces.
- `GET /api/v1/metrics/program` gains `output_clocks[]` (fps, outputs, ticks, lateness p50/p99/max,
  skipped ticks, dropped offers, late latches, dropped audio).
- **Not in slice C:** takes/patches onto a rate output, latching sources/layouts/Preview (only
  `bus:program` is latched), a shared encoder per equal-format output on one lane, blended
  conversion, live fps change (an fps change restarts the run through the normal apply path).

### 12.7 Program stays special

A slot patched to `me1.program` (or Clean, Preview) carries the mixer's result, so every cut,
dissolve and wipe is on the output as pictures: the output "takes" Program. Patching an output slot
to or away from Program is an output take (a clean cut). Re-patching a mixer input that is on PGM
changes Program and is guarded (§12.8). Nothing in the patch can move, reset or slow Program; a
passthrough or per-output clock fault affects only its output.

### 12.8 Plan, take, salvo API

```text
GET  /api/v1/patch                         the live patch, per plane, filtered per object
POST /api/v1/patch/plan                    1..64 crosspoints: path, cost, refusals; no change
POST /api/v1/patch/take                    1..64 crosspoints, Idempotency-Key, 202; atomic at one tick
GET  /api/v1/patch/sources                 patchable sources with their essences (tracks, subtitles)
```

Request (plan and take):

```json
{ "crosspoints": [
    { "plane": "video", "destination": {"output": "hls-1", "slot": 0}, "source": {"layout": "NewsOne"} },
    { "plane": "audio", "destination": {"output": "hls-1", "slot": 0}, "source": "follow" },
    { "plane": "video", "destination": {"mixer": "me1", "input": 1}, "source": {"source": "abc-news"} } ],
  "on_air": "protect" }
```

`source` is `{"source": id}`, `{"source": id, "track": i}`, `{"layout": id}`, `{"bus": "program"|"preview"|"clean"}`,
`"follow"` (audio) or `"none"`.

**Atomic at one tick.** The control plane authorizes and validates every member first (any 403 or
422 changes nothing and burns no idempotency key), then admits the whole set's resource delta
(below) and sends it as one command. The engine primes every member (fresh feed by ADR-0104's
rule; destination encoder or picture bridge open and warm) off every clock: the take state machine
runs on the router (the bake consumer, ADR-0108 §4.5) and in the switcher tick driver's one
held-command slot; neither waits. When every member is ready the router picks one adoption tick T
and applies all members at T: mixer inputs at T's compose, output video slots at T's window, audio
slots at the grid boundary G(T).

- **Keying at T.** Every output-video member moves at an IDR at T. Encoded destinations are forced
  at T (the force counts against each destination bus's 2 s floor; a bus inside its floor makes the
  set wait for the floor to expire, at most 60 ticks). A passthrough member of a multi-member set
  moves at T onto its **picture bridge**, never at the source's next IDR; if its picture bridge
  cannot be admitted, the whole set is refused `capacity` at plan and at admission (a lone
  passthrough take may still wait for a source IDR, §12.5).
- **Bounds.** Freshness at most 50 ticks and opens at most 90 ticks from admission, then a key wait
  of at most 60 ticks; a set not adopted within **150 ticks** of admission is refused with its
  first cause (`feed-not-fresh`, `encoder-not-ready`, `capacity`) and nothing changes. Program's
  clock and every other output's clock run unchanged throughout; until T every member's destination
  carries its previous source.
- If any member fails, nothing changes and every member gets the same refusal. A single take for a
  member that lands first supersedes the set as a whole (ADR-0108 §6.2).
- **Audio of a member that keeps its video** (#308 reviews A-3, A-4). Its audio change is part of
  the shared decision: the slot move is gated on that member's grouped (no-cut) move, and the set
  is proposed only once that audio is ready (bus warm for 2 AAC frames, `AudioSpecificConfig`
  identical to the program's), else the set waits or is refused whole. An output that reads the
  shared program stage gets a new private bus. An output that already reads a private bus gets a
  **staged** second bus. It is opened at preparation carrying the same audio as the bus on air,
  and it is the only bus that fades to the new audio at G(T). The bus on air is never touched
  before the decision. When the group applies, the slot moves onto the staged bus at G(T) and the
  old bus closes. When the group is refused, superseded or failed, the staged bus closes, the
  output keeps its old audio, nothing fades and the choice is restored. There is at most one staged
  bus per output (a newer change replaces it), and it counts as a live private bus against the
  dynamic audio-stage cap.

**Admission of a multi-crosspoint take (per principal; §4.3 and §6.4 carried forward).**

1. Every session, convert (aux canvas), decode resize, per-output clock and picture bridge the set
   reserves counts against the **taking principal's** caps (`routing.max_encoders_per_principal`,
   default 2) and the global caps of §7 and §12.10 from the moment of reservation. The set is
   refused `capacity` before any open when its delta would exceed a cap.
2. Every reservation is released on refusal, supersede or deadline; a superseded in-flight set
   releases its reservations before the superseding take reserves.
3. One `POST /patch/take` counts as **one** take against the 10/s per-principal limit and as one
   take per distinct destination against that destination's 2/s limit, so 64 crosspoints cannot
   multiply either budget.
4. An on-demand picture bridge is charged to the principal that patched the slot (§12.5); at its
   cap the slot stays on the slate bridge.

**Mixer input on PGM.** Re-patching an input currently on PGM changes Program at T. Default
`on_air = "protect"` refuses it (409 `on-air-protected`); `"allow"` applies it as a cut on Program;
during an AUTO on that input it is always refused.

**Typed refusals** (RFC 9457 `type` suffixes, also as `patch.take` outcomes): `capacity`,
`feed-not-fresh`, `slot-medium-mismatch`, `slot-format-unsupported`, `on-air-protected`,
`feed-cycle`, `unknown-source`, `unknown-slot`, `encoder-not-ready`, `superseded`.

**Authorization (per object, both ends; §6.3 applies unchanged for the source end).**
- Output slot: role Write and `authorize_scope(ObjectAndOutput { object: output, output })`
  (the output axis, #329 F2).
- Mixer input: `authorize_object(me1)` and `authorize_scope(Program(program))`, as switcher selects.
- Source: Read on the source; a layout needs its whole source closure; a bus needs Program scope.
- Every body (plan, 409, `GET /patch`, `patch.take`) redacts sources and destinations the caller
  cannot read; `patch.take` is delivered per destination with that destination's scope.
- Limits: 2 takes/s per destination, 10/s per principal (one request = one take), 64 crosspoints per
  request; the per-principal encoder and linger caps of §4.3 apply to everything a patch reserves.

**Salvos.** A stored `Salvo` gains `patch: Vec<Crosspoint>`; `POST /salvos/{id}/take` with patch
members runs the same atomic path. A salvo with only layout/sources/tally/UMD keeps today's
semantics.

**Aliases.** `POST /routing/output/take` and `/routing/plan` with an output target are a
one-crosspoint patch on the output's slot 0 (video, plus audio when given), with today's bodies and
responses. `POST /switcher/commands/select_*` accept `input` as well as `source`; with inputs
declared, a bare `source` selects the input that source is patched to, or 422 `not-on-an-input`.

**Persistence and restart truth (#329).** The patch is part of the accepted state:
`switcher.mix_effects[].inputs`, each output's `format`/slots, and the output-slot crosspoints in
`patch` (replacing `[[routing.output]]`, which is read as slot 0 of that output). It is written
after `applied` only, under the config-mutation lock, and is never spliced from the boot file. At
boot the engine starts from it; `GET /patch` is built from the engine's live readback (each slot's
current source, path and state), never from the document. A persisted crosspoint the engine cannot
honour at boot (source gone, slot removed) starts the slot on its default and raises an alarm.

**As built in slice B (#342, part B2).**
- **Output slots in `/patch`.** `GET /patch` gains `outputs: [ { output, format, video: [ { slot: 0,
  live, source, path, pending, degraded } ], audio: [ { slot, track, language, source: "follow" } ] } ]`.
  - The video slot comes from the engine's live readback (`RoutingLive`, the router snapshot), and
    the audio slots from the accepted output config (`slots.audio`, else one program slot).
  - With no readback for the output (no running engine, routing unavailable, or the output not in
    this run) the slot is `live: false` with `source` and `path` null: its live state is unknown and
    is never reported as Program (review T-M2). With a readback it is `live: true`.
  - An output is listed only if the caller passes the output axis that the patch route checks
    (`ObjectAndOutput` + `authorize_output`). A feed it cannot read is `{redacted: true}`.
- **Single-output takes.** `POST /patch/plan` and `/patch/take` accept the crosspoints of ONE output:
  - video slot 0 with `{source}`, `{bus}` or `{layout}` (a stored layout, routable since #368);
  - optionally audio slot 0 with `"follow"`. Named, it rides the video take exactly as the alias's
    `audio: "follow"` does (the engine take carries Follow, an explicit audio choice is replaced and
    the persisted row's audio becomes follow, and the two routes replay each other). Omitted, the
    output keeps its current audio choice, as the alias without `audio` (review T-M1).

  A layout on video slot 0 behaves as on the alias:
  - its id AND its whole current source closure are authorized (one generic 403) in the shared
    authorize step, before any output or feed existence answer, so a denied closure is never a
    404-vs-403 oracle on the output (review T-A1); a replay re-authorizes the closure;
  - an unknown layout is `unknown-source` in the plan (422 `unknown-feed` on take);
  - a layout for another canvas, one that does not solve, or one with a translucent cell is
    `layout-not-admissible` (a plan refusal, 422 on take);
  - no free layout canvas is `aux-capacity` (a plan refusal, 409 on take);
  - a layout is composed at the canvas size, so its path is P2 only on a canvas-sized base key and P3
    (+1 convert on the key's worker) on a formatted one.

  Other requests are refused:
  - video slot ≥ 1 → 422 `unknown-slot`;
  - other audio slots → 422 `slot-medium-mismatch` (they are fixed by config in this slice);
  - `subtitle` crosspoints: see part F2 below (#345);
  - a layout or bus on a mixer input → 422 `unknown-source` (#307).

  A request carries either mixer-input crosspoints or one output's crosspoints. Two outputs, or a
  mixer input plus an output, → 422 `unknown-slot`: atomic multi-destination sets arrive with patch
  salvos (slice E, #308). *Superseded by slice E2: such a request is now an atomic set (below).*
- **Plan.** The plan reports the §12.4 path (`P1` when an encoded bus with key (picture, format,
  settings) is live, with Program at the output's format always its base key; `P2` when the picture
  is identity at the output's format; else `P3`). It also reports `cost` = { `new_encoders`,
  `converts`, `sessions_in_use`/`sessions_max` (whole-system principals only), `fits` } and the
  existing plan refusals.
- **`/routing/output/take` is the slot-0 alias.** An output take goes through exactly the same
  machinery as that route:
  - one shared function (`take_output_slot0`);
  - the take-scoped idempotency store, under one shared key namespace, so a key replays across both
    routes;
  - the same per-output 2/s and per-principal 10/s limits;
  - the bounded `try_send`, the `route.output` outcome, and persistence on `applied`.

  The patch take answers `202 {operation_id, status: "accepted"}`; the alias keeps its own bodies.
- **Authorization (review round 1).** Both routes, and `GET /routing`, check the output end with
  one function, `authorize_output_end` (object AND output axis, `ObjectAndOutput`). This is an
  intentional change of the slice-1 contract of `/routing/output/take`, which checked the object
  axis only. A take key is bound to the whole take it was first used for (output, video feed and
  explicit audio feed), on either route:
  - the same key with another output, feed or audio is 409 `conflict` and enqueues nothing;
  - a matching replay is re-authorized under the caller's current grants, so a revoked axis is 403
    before any operation id or outcome is returned.
- **Plan identity.** The plan's P2 is the aux thread's own pass-through predicate
  (`routing_aux::passes_through`), so plan and engine cannot drift. Program and Clean are P2 only on a
  canvas-sized base key, and so is a routed layout. A source or the PVW source is P2 when its newest tile has the output's
  size, is opaque and carries the canvas colour; any fit of an equal-size picture is the identity.
- **Audio slot 0 in `GET /patch`.** It reports the output's accepted audio feed exactly as
  `GET /routing` projects and redacts it (default `follow`).

**As built in slice F (#345, part F2): live subtitle re-patch.**
- **Request.** `POST /patch/plan` and `/patch/take` accept plane `subtitle` crosspoints,
  destination `{output, slot}`, source `{"source": id}` or `"none"` (unpatch). A request with a
  subtitle crosspoint carries ONLY subtitle crosspoints of ONE output, each slot once; mixing
  with video/audio, a second output or a repeated slot → 422 `unknown-slot`. A slot ≥ the
  output's declared `slots.subtitle` count → 422 `unknown-slot`; an output kind whose medium
  carries no subtitles (`subtitle_max = 0`) → 422 `slot-medium-mismatch`; a `{layout}` or
  `{bus}` → 422 `slot-medium-mismatch` (subtitle essences come from sources).
- **Authorization** is the video output path's, in the same order: role Write, then for every
  crosspoint `authorize_output_end` (object AND output axis) and Read on the named source, all
  BEFORE shape and any existence answer (review T-A1): a denied caller gets 403, never 404 or
  a 422 that reveals the output or source. A replay re-authorizes.
- **Plan.** Each crosspoint has path `subtitle`. An unknown source is an `unknown-source`
  refusal in the plan (422 `unknown-feed` on take, the video take's mapping). A source that
  declares no `captions` (absent or `off`) gets `note: "source-has-no-captions"`: not a
  refusal, the slot then carries an empty track.
- **Take.** The take-scoped idempotency store under the slot-0 key namespace
  (`slot0_take_key`): a key is bound to the whole take (output + slot→source map, sorted by
  slot), so the same key with another body, or with a video take, is 409 `conflict`; a replay
  answers its first operation and never re-applies. One request is one take against the
  per-output 2/s and per-principal 10/s limiter. `202 {operation_id, status: "accepted"}`.
- **Engine.** `OutputRouting::try_take_subtitles` (wait-free, no channel). The run publishes
  its route tables, keyed by output config id, on the `OutputRoutingHandle`
  (`with_subtitles`), behind a per-run subtitle gate (a control-plane mutex the sampler never
  takes; the sampler holds its own tables and only loads them once per tick). The adapter
  RCU-replaces the output's `SubtitleRoutes` table under that gate
  (`OutputRoutingHandle::repoint_subtitles` → `subtitle_slots::repoint`). Admission ends as soon
  as the run can no longer sample: teardown ends the gate the moment the clock returns (before
  the egress join and ingest teardown), the bake consumer ends it wait-free on any exit (it
  holds `SubtitleConsumerExit`, one atomic swap), and `SubtitleRunEnd` still ends it on every
  other exit path of `drive_streaming`. A re-point has ONE linearization point: the
  compare-exchange of the run's admission state from live to writing, taken before the output
  lookup and before anything is published. It fails on an ended run (refused, nothing
  published); once it succeeds the table is published and the take is applied, with no
  rollback: a consumer that exits afterwards may have sampled it, which the contract allows,
  and it is persisted either way. The consumer never waits on a writer. A take that loaded the
  handle before the run ended or was replaced is refused and never mutates the obsolete table,
  and the live readback of an ended run is gone. No running engine, or an ended run (for any
  output, in the run or not) → 503 `engine-busy` (key freed, rate slot refunded); in a live
  run, an output it does not sample (not in this run, or slots declared after it started) →
  `subtitle:refused:not-in-run`, nothing changes. Without an output-routing seam the routes answer 409 `routing-unavailable`
  as the video path does.
- **Landing tick (honest contract).** `subtitle:applied` means the route table was swapped. The
  outcome's `tick` is a completed-tick lower bound observed before the swap (the sampler
  publishes a tick only after reading every table of that tick; `0` means possibly no tick
  completed yet); it is not a landing tick. A sample already in flight finishes on the old
  table; the first table read that STARTS after the swap sees the new route (its old cue ends
  and the new one may start at that tick), unless a later take supersedes it first (then this
  one is never sampled) or the run ends first. Shed items are not sampled, so no tick index is
  promised.
- **Ordering and bounded persistence.** One serialization (the control plane's subtitle queue
  lock) covers admission, the engine swap, the take's settlement and the enqueue of its
  outcome with a monotonic sequence, so the queue order is the swap order. The queue is
  bounded (`MAX_PENDING_SUBTITLE_PERSISTS` = 16, queued plus in flight): a take that finds it
  full is refused 503 `engine-busy` BEFORE the engine is asked (no route changes, key freed,
  rate slot refunded). ONE serial worker task drains it: per batch it coalesces each
  (output, slot) to the highest-sequence source, persists each output's
  `slots.subtitle[i].source` under the config-mutation lock, keeping the accepted output
  identities (`persist_subtitle_routes`), only for `applied` outcomes, then publishes the
  outcomes on `route.output` in swap order. A run builds each slot's route from the accepted
  state, so a restart starts from the last swapped source.
- **`GET /patch`.** Each output gains `subtitle: [{slot, format, language, name, live,
  source}]`, decided per slot: from the engine's live route table when the running engine has
  that slot (`live: true`), else from the accepted config (`live: false`: no run, an ended run,
  an output not in this run, or a slot beyond the run's shorter table). A source the caller
  cannot Read is `{redacted: true}`; an unpatched slot is `null`.

**As built in slice E1 (#308, engine half; the HTTP/salvo/UI PRs follow).**
- **Handshake.** A set's two halves meet in one `SetArm` (`multiview-engine/src/patch_set.rs`), a
  cell of atomics written only by `compare_exchange`, so the clock never locks, allocates or awaits
  to take part. States: `Pending → SwitcherReady → Proposed(T) → Applying(T) → Committed`, with
  `Refused(reason)` reachable from `Pending`, `SwitcherReady` and `Proposed`; the reason rides in the
  same byte, so refusal and reason are one CAS and the first terminal write wins. `Applying` is the
  switcher's claim on `T` before it touches the input table, so a refusal racing in from the router
  either wins (nothing applied) or loses (the patch commits at `T`); a mixer patch composed at `T` is
  never contradicted. A missed or repeated `T` (`Proposed` → `SwitcherReady`) and a rejected frame at
  `T` (`Applying` → `SwitcherReady`, the table restored) hand the set back to the router.
- **Switcher.** `SwitcherVerb::PatchArmed { set, arm }` lives in its own one-set slot beside the held
  take, so an armed salvo never blocks a Cut or AUTO; a second armed set while one is held is refused
  `engine-busy`. It is validated at drain, marked `SwitcherReady` once its new Program source (if
  any) is fresh, and applied only on the drain of `T`, after the tick's commands, re-validated there
  (a Cut that moved PGM onto a member's input refuses the set `on-air-protected`). Work per tick is
  O(1) except one O(members) validation on `T`. Its outcome is published on `T`'s commit.
- **Router.** `OutputRoutingHandle::try_take_set(TakeSet)` uses the existing bounded mailbox (one
  slot per set; ≤ 64 members, distinct outputs). Admission at drain refuses the set whole when a
  member is unroutable or when its new encoder opens exceed the principal's or the global cap
  (0-subscriber lingers are closed first). The opens are reserved at admission; single takes
  (`has_capacity`) count the reservations, and every reservation is released on refusal, supersede
  or deadline. Members prime/open/warm through the take machinery and park in `Phase::Ready`; a
  no-op member (already on its bus) parks at once. When every member is ready and the arm is
  `SwitcherReady`, `T = max(router tick + 2, clock's last composed tick + 3)`, delayed to the 60-tick
  force floor of any member key other outputs watch, never past the deadline. The router forces an
  IDR at `T` on every member key, registers one grouped dispatcher move and proposes `T`. A single
  take or set on any member output supersedes the whole set. Freshness keeps its 50-tick and opens
  their 90-tick member bounds; a set not adopted within `SET_ADOPT_DEADLINE_TICKS = 150` ticks of
  admission is refused with its first cause.
- **Dispatcher group commit.** `rebind_group` registers every member move at window `T` exactly, and
  the group is decided once for every member. It applies iff the arm committed at `T` (or the set has
  no mixer half) and every member key is usable, its window `T` complete, opening on a gated RAP and
  within the output's parameter-set rule. A member window that is not complete yet holds the
  decision. That member's binding and every other member binding wait at window `T`, at most
  `MAX_PENDING_WINDOWS`; then the group is refused. Window `T` is never delivered before the
  decision. Bindings with no grouped move are never held; at most 64 groups.
- **Residual fault.** If a member's encoder dies after the mixer half committed at `T`, the outputs
  cannot follow: each output member reports `refused:encoder-not-ready`. The router counts it in
  `set_partial` (snapshot) and logs `set-partial`. This is an encoder fault after commit, not an
  admission refusal; Program and every other output are unaffected.
- **Seam.** `OutputRouting::try_take_set(OutputTakeSet)` is defaulted to refuse (`Unroutable`); the
  run's adapter implements it, mapping each member like a single take. One `OutputOutcome` per member
  carries the set's `operation_id`. The pipeline hands the router the switcher's applied-tick cell
  (`SwitcherControl::applied_tick_cell`).
- **Deviations from the E1 design note.** These are recorded here and in the note:
  - the extra `Applying` state, which closes the commit-vs-refusal race;
  - the switcher's own deadline backstop for a ready-but-never-proposed set: 150 + 16 ticks
    (`SET_SWITCHER_GRACE_TICKS`; the router normally refuses first);
  - `refused:on-air-protected` added to the router's refusal kinds;
  - per-member freshness and open bounds reuse the single-take constants.

**As built in slice E2 (#308, HTTP + salvos; the UI follows in E3).**
- **What is a set.** A `POST /patch/plan|take` whose crosspoints touch two or more destinations
  (several outputs, or mixer inputs plus outputs) is an atomic set. One mixer patch, or the slots of
  one output, keeps its exact single-destination path, bodies and key namespace (the slot-0 alias).
  The slice-B refusal of multi-destination requests is removed. A destination named twice (the same
  mixer input, or the same plane of one output slot) is 422 `unknown-slot`.
- **Order of checks** (the security contract):
  1. role, then count (1..=64);
  2. one layout read per DISTINCT layout id, at most 4 per request (else 422 `unknown-source` "too
     many layouts in one set"), each under the layout-read semaphore and only after every
     destination and layout id passed authorization;
  3. authorize EVERY member's both ends (the shared `authorize`), then shape;
  4. the set key's replay or conflict;
  5. existence and plan gates per member (mixer `check`, the on-air guard; per output
     `resolve_feed`, audio gate, engine plan);
  6. limits, then the encoder delta, then reserve, then enqueue.

  Any 403 or 422 changes nothing and burns no key.
- **Limits and capacity.** A set's destinations are checked and recorded against the SAME two
  limiters a plain mixer patch and a single-output take already use, never a third independent
  budget (#308 review B3, fixed in slice E2): mixer destinations (`me1.in<N>`) against
  `state.patch_limiter` (as `take_patch`'s own admission), and output destinations (output API
  ids) against `state.output_routing`'s `control.limiter` (the one `take_output_slot0` uses for
  `/routing/output/take` and the slot-0 alias of `/patch/take`). Each distinct destination counts
  one take regardless of how many crosspoints of that destination the set carries, so 64
  crosspoints never multiply either budget — and alternating single-output takes with
  multi-destination sets on the SAME output cannot double that output's 2/s budget by routing one
  path through `patch_limiter` and the other through `control.limiter`. The principal is charged
  once per limiter the set's destinations touch: a mixer-only set charges only `patch_limiter`'s
  principal window, an output-only set charges only `control.limiter`'s, and a mixed set charges
  both, so it cannot escape either principal budget by hiding part of its destinations behind the
  other limiter. Admission is ONE atomic operation across every limiter the set spans
  (`TakeLimiter::admit_across`, #308 review A6, fixed in slice E2 round 2): it locks every
  participating limiter's mutex at once, in one consistent order (by pointer address, so two
  concurrent set admissions naming the same limiters never deadlock each other), checks every
  destination and principal window under those locks, and only once every limiter has passed does
  it record on any of them. The earlier shape (`check_set` on every limiter, then `record_set` on
  every limiter, two separate lock acquisitions) left a window where a concurrent admission — a
  single-output `admit` on `control.limiter`, or another set's own two-step admission — could pass
  its own check before either of this set's `record_set` calls ran, so two concurrent takers of an
  output's last slot could both be admitted; `admit_across`'s single locked critical section closes
  it, and single-output `admit` stays mutually exclusive with it because both lock the same mutex.
  A refusal on any participating limiter charges nothing anywhere (every lock is released first).
  The charge itself is tracked as a `SetCharge` (which limiter, which destinations, the one
  principal, the instant) and is refunded — on every destination and the principal window, on
  every limiter, exactly once each — on every unsuccessful exit AFTER admission: the set's own
  encoder-delta capacity check, an idempotency-store capacity or conflict, a lease failure, and a
  failed `try_take_set`/`PatchArmed` enqueue (#308 review A7, fixed in slice E2 round 2); a replay
  of an earlier 202 answers from the idempotency store before `admit_across` ever runs, so it never
  charges anything to refund. `take_set` wraps the charge in a drop-refunds-unless-committed guard,
  so an admission path with several early-return exits cannot forget one; only a set that actually
  reaches the engine (armed and/or enqueued) keeps its charge, exactly as a single take's own
  `TakeLimiter::refund` already does for `POST /routing/output/take`. The set's
  NEW encoder delta counts members whose plan needs an encoder, deduplicated per identical
  engine encoder identity: the router's sharing key (feed at the output's format, the output's
  encoder settings and its landed live reset's settings), read through the defaulted seam
  `OutputRouting::encoder_identity`. Same feed and format with different encoder settings is two
  encoders; an unknown identity counts the member as its own encoder, never under-counting. It is
  checked against the caller's cap and the global sessions. The cap
  comes from a new defaulted seam, `OutputRouting::principal_sessions`, which the run adapter reads
  from the router snapshot (`principals_held`, `max_per_principal`). The router rebuilds
  `principals_held` only when a holding changed (a key created, adopted or retired, an open started
  or ended, a set reservation changed); an unchanged snapshot publication on the bake consumer
  shares the cached list without a scan or an allocation. Over the cap is 409
  `capacity`, before anything is enqueued. The engine's own admission still refuses an over-cap
  set whole.
- **Enqueue.** With a mixer half and outputs, the switcher's `PatchArmed` is sent first (bounded
  `try_send`, under the PGM/PVW lease owner exactly as a mixer patch), then `try_take_set` with the
  shared `SetArm`. If the second fails, the arm is refused `engine-busy`: the switcher drops its
  half and reports it refused, which releases the leases. The key is then released and the answer
  is 503. A set of outputs only has no arm.
- **Idempotency.** The set store is bounded: 1,024 records, 256 per principal, and pending records
  are never evicted. It is separate from the slot-0 take store and from the global store. Keys are
  namespaced `patch-set` (`/patch/take`) or `salvo-take:<id>` and bound to a SHA-256 of the
  canonical body (crosspoints sorted, `on_air`). The same body in any order replays its first 202
  without re-planning. Another body is 409 `conflict`. The key record and the set's pending
  outcome slot are reserved under one lock, so concurrent admissions never exceed the 256
  pending bound; every failed enqueue releases both, and settlement or the deadline frees the slot.
- **`patch.take`.** The event is `{operation_id, tick, outcome: applied|refused, refusal?,
  destination}`. An off-clock aggregator task, fed by the bounded engine event stream, collects
  each output member's `route.output` and the mixer half's `switcher.operation` (all carry the
  set's operation id).
  - It publishes one event per destination: an output's on topic `outputs`, scoped ObjectAndOutput
    on that output; the mixer's on `switcher`, scoped ObjectAndProgram on me1/main. Realtime
    filtering therefore redacts what a principal may not read.
  - `applied` requires every member applied at the same tick. Otherwise the set is `refused` with
    the first cause, mapped to the typed kinds: `unroutable` → `slot-medium-mismatch`,
    `format-mismatch` → `slot-format-unsupported`; `feed-not-fresh`, `capacity`,
    `encoder-not-ready`, `on-air-protected` and `superseded` as is. The mixer half's
    `refused:<code>` goes through the same mapping as an output member's.
  - At most 256 sets wait for their outcome (admission fails closed with `idempotency-capacity`
    beyond). A set without a final outcome 10 s after admission is published `refused` /
    `deadline`.
  - Nothing new persists: applied outputs persist through the `route.output` relay, the mixer half
    through the mixer persist relay.
- **Patch salvos.** `Salvo` gains `patch` (the `/patch` crosspoint JSON; config-side
  `PatchSourceSpec` with hand-written serde, never `untagged`) and `on_air` (default `protect`).
  - Validation: ≤ 64 members, no destination twice, and a patch alone counts as changing
    something. The document validation resolves patched sources and mixer inputs.
  - `PUT /salvos/{id}` authorizes every member's both ends at store time and checks that the named
    outputs and layouts exist.
  - `POST /salvos/{id}/take` re-authorizes the salvo id and every member under the caller's current
    grants. It then runs the same path with the request's key in `salvo-take:<id>`: the set path
    for two or more destinations; for one mixer patch or one output, the same set store and
    `patch.take`, since a salvo is always a set. When the salvo also recalls a
    layout/sources/tally/UMD, that recall is submitted exactly as before. The 202 carries
    `recall_operation_id`.
  - `POST /salvos/{id}/plan` returns the patch plan. `arm` keeps its legacy meaning. A salvo with
    only legacy fields keeps its path byte-for-byte.
- **Plan.** A set's plan lists every member in request order. It adds `set: {new_encoders, fits}`,
  and `can_take` requires every member and the delta to fit. OpenAPI declares the `200` of
  `POST /patch/plan` and `POST /salvos/{id}/plan` as `anyOf` `PatchPlan` | `SetPlan` (`SetPlan`
  flattens `PatchPlan`'s fields and adds `set`, and `PatchPlan` has no `additionalProperties:
  false`, so a genuine `SetPlan` body also matches the `PatchPlan` arm; `oneOf`, which requires
  exactly one match, would reject every real set-plan response — #308 review A5), and the `202` of
  `POST /salvos/{id}/take` as `oneOf` `AcceptedBody` | `PatchAccepted` (document-only schemas; the
  Rust types stay distinct).
- **Deviations from the E2 design note.**
  - The set key's replay/conflict is checked right after shape, before existence and plan gates,
    not after them. This follows the slot-0 alias: a replay never re-plans, which matters because
    the set may itself hold the encoders a fresh plan would count.
  - A patch salvo with a single destination also goes through the set store and `patch.take`,
    rather than the single-destination alias, so a salvo's outcome always has one shape.
  - `validate_salvos` does not check output ids or layouts: the document has no output API ids,
    and layouts live in the layouts library. `PUT /salvos/{id}` checks them against the accepted
    state, and a take re-checks everything.
  - Sets whose members all applied but not at one tick are reported `refused` / `set-partial`,
    never `applied`. This is the E1 residual fault.
  - The pending-set bound (256) refuses new sets at admission instead of evicting the oldest
    settled set, because settled sets leave the pending map at once. The design note's "evict
    oldest settled" applies to the key records.
  - The subtitle plane is not implemented (#345). The event's `destination` and the crosspoint
    `plane` and `destination` shapes take a later `{output, slot}` subtitle member unchanged.

### 12.9 The Routing page (#308)

The Routing page becomes the patch matrix: **Video | Audio | Subtitle** tabs; rows are sources
grouped Buses / Layouts / Players (VT) / CG / Generators / Sources; columns are mixer inputs
(`in1 … inN`, labelled) then outputs, each expanded into its slots. A cell shows the state glyphs
of §8 plus the path: `⇢` passthrough, `=` shared, `◇` converted. Selecting cells arms a salvo
("Take all"); the take lock and the on-air confirm apply to any crosspoint that changes Program.
The Outputs page edits an output's format and slots, with "Applying resets this output (about N s);
Program and other outputs are not affected". The Switcher page shows the numbered inputs with the
patched source and its tally.

### 12.10 Cost, admission and tests

**Cost per path** (measured numbers where they exist; mda001 RTX 4060, Xeon W-2133):

| Work | Cost | Source |
| --- | --- | --- |
| Passthrough of a 1080p30 H.264 6 Mb/s stream | one memcpy per AU and a restamp; no decode, no session | design (to be measured in slice D: CPU per stream) |
| NVENC 1080p30 H.264 session | 3.3-3.8 ms latency, +1 of the per-system cap (12) | §7 |
| NVDEC 1080p decode | no session cap; bounded by engine MP/s | `docs/architecture/hardware-and-efficiency.md:155,212` |
| Integer box convert 1080p | 14.1 ms/frame one core (42 % of a core) | §7 |
| `cover` crop + scale 1080p → 1080x1920 | same scaler, a crop rectangle: ≤ 14.1 ms | to be measured in slice B |
| Stereo AAC encode | 2.7 % of a core | §7 |
| Slate bridge | 0 sessions (pre-baked once, CRF, < 5 MB) | ADR-0030 §4 |

Admission adds to §7: decodes (and MP/s) per source; converts (aux canvases, `routing.max_aux_canvases`);
encoder sessions (per output now, since formats differ); per-output clocks (`routing.max_output_clocks`,
default 2). The plan reports each delta; a refusal is 409 `capacity` with the resource.

**Tests owed per slice** (in addition to §9): mixer-input patch applied at one tick with tally and
audio-follow-video unchanged; a patch on the PGM input refused under `protect`; a salvo across
outputs and mixer inputs lands on one tick (pixel and PTS probes on each stream) or changes nothing;
a multi-crosspoint take where one member cannot key or prime (a destination bus inside its force
floor, a passthrough member without an admitted picture bridge, a never-fresh source) leaves every
member's destination unchanged until the single adoption tick, or refuses the whole set within 150
ticks, while Program's tick count and PTS are unchanged; an output format reset leaves Program's
tick count and PTS and another output untouched; passthrough: across 10 min exactly one AU per tick, the run's first IDR
has DTS equal to the move tick, every later AU has DTS = previous DTS + 1 tick and PTS − DTS equal
to the source's reorder offset (a B-frame run keeps its non-zero reorder), and slate and picture
bridge AUs have PTS = DTS = tick; a cold start and a restart with a persisted passthrough patch emit the encoded path or the
format slate from the output's first tick, a source stall bridges on the same tick (no hole, no
repeat beyond the bridge) and returns not before 30 stable ticks, a parameter change bridges, writes
the medium's discontinuity and returns not before 300 stable ticks, a 200 ppm drift both ways keeps
the buffer within bounds and corrects only at IDRs, a wedged demuxer cannot move the output clock;
per-output clock: 25 fps output on a 29.97 Program has exactly one frame per tick, a Program cut
lands on one output frame, A/V offset within one source frame plus one tick. **Chaos/soak per R3
slice:** take flood and salvo flood (2,000/s, almost all 429); a principal at its encoder cap
flooding multi-crosspoint takes that all refuse never raises any other principal's held-session
count and never starves another principal's admissible take; a dying source on every path; a
wedged convert thread; a wedged per-output clock (only its output stops); and the Program
protection bound on mda001.

### 12.11 Slices (epic #303)

| Slice | Gives the operator | Issue | Risk |
| --- | --- | --- | --- |
| ADR-0108 s2 | explicit audio feed, Clean (in flight, lane route-s2) | #305 | R3 |
| **A** | numbered mixer inputs and the mixer patch: "ABC News on Source 1"; `GET/POST /patch` for mixer inputs; PGM/PVW select inputs; on-air protection; the Switcher page shows inputs | #341 | R3 (clock-side lookup) |
| **B** | output slots and per-output format at Program's frame rate: size, colour profile, aspect + fit (9:16 cover), N audio slots where the medium allows; live change resets that output only; output slots in `/patch` | #342 | R3 |
| **C** | per-output clocks: another frame rate per output | #343 | R3 |
| **D** | passthrough with bridges, drift and discontinuity rules | #344 | R3 |
| **E** | patch salvos (one tick, all planes, outputs and mixer inputs) and the patch matrix page | #308 (re-scoped) | R2-R3 |
| **F** | subtitle slots (WebVTT renditions, A53 in-band) | #345 | R2 |
| ADR-0108 s3, s4 | layout as a patch source; layout and buses as mixer inputs | #306, #307 (re-scoped) | R3 |

Every slice is shippable alone and carries, as mda001 acceptance, the Program protection bound of
§10 (p50 +1 ms, p99 +2 ms, max +5 ms and below 16.7 ms, `frames_repeated` = 0, HLS PTS delta 3003),
plus its own acceptance in its issue.

### 12.12 What is superseded

- §2.1 "every output has one video feed and one audio feed": an output has slots (§12.2-§12.3).
- §2.2 "different cadence or canvas size … not the operator's request": withdrawn; formats §12.3,
  clocks §12.6.
- §4.2 step 5 "an output's format never changes on a take": still true for a take; a format
  change is now a supported Class-2 reset of that output (§12.3).
- §4.2 step 4's slice-1 refusal of parameter-set changes on non-TS outputs: replaced, per slice,
  by §12.5's muxing rules.
- §6.1 `[[routing.output]]`: read as slot 0 of the output's patch; new writes go to `patch`.
- §6.2 `POST /routing/salvo/*`: replaced by `POST /patch/take` with many crosspoints and
  `Salvo.patch`; `/routing/output/take` stays as an alias.
- §6.1 persistence and the boot splice: replaced by §12.8 (store-backed, live readback; #329).
- §10 slice 5: replaced by slice E.
- ADR-0030's `Passthrough` as a Program kind: passthrough is a path of one crosspoint (§12.5),
  reusing GP-1..GP-7.

Everything else in §1-§11 stays: encoded buses and the subscription move, the move gate, the take
gate, the AAC grid and private-bus rule, isolation, admission, and the slice-1/2 code.
