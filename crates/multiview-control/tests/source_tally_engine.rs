//! #1070 contributor tally, end to end on the REAL engine: the switcher
//! frame hook and CPU compositor produce each frame; `TickRecorder` turns it
//! into the `EngineTick` the clock publishes; the tally sampler reads the
//! control-plane state exactly as in a run. CUT, MIX (first and last
//! contributing frame), a DSK, a one-frame appearance between samples, a
//! last-good repeat, the hold time, aliases, `track:` and `preview` audio,
//! and a selected source with no picture.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../multiview-engine/tests/support/keyers_rig.rs"]
mod rig;

use std::sync::Arc;
use std::time::{Duration, Instant};

use multiview_control::resource_store::ResourceInput;
use multiview_control::source_tally::{
    derive, sample, SamplerCursor, SourceTallyBoard, SourceTallyState, TallyInputs, HOLD,
};
use multiview_control::{AppState, EngineProjection, EngineStateSnapshot, TickRecorder};
use multiview_core::switcher::{FrameCount, SourceRef};
use multiview_engine::switcher_control::{SwitcherControl, SwitcherVerb};
use multiview_engine::{CompositedFrame, EnginePublisher};
use rig::{cmd, dsk, step, usk, Rig, LUMA_A, LUMA_B, LUMA_FILL};

fn app(switcher: &SwitcherControl, ids: &[(&str, &str)]) -> AppState {
    let (tx, _rx) = multiview_control::command_bus(4);
    let (keys, _) = multiview_control::auth::provision_admin_keys(Some("fixture".into()));
    let state = AppState::new(
        Arc::new(EnginePublisher::new(64)),
        tx,
        Arc::new(multiview_control::InMemoryRepository::new()),
        Arc::new(keys),
    )
    .with_switcher(switcher.clone());
    for (id, kind) in ids {
        let body = if let Some(player) = kind.strip_prefix("player:") {
            serde_json::json!({ "id": id, "kind": "media_player", "player": player })
        } else {
            serde_json::json!({ "id": id, "kind": "test" })
        };
        state
            .sources
            .create(
                id,
                ResourceInput {
                    name: (*id).into(),
                    body,
                },
            )
            .unwrap();
    }
    let routing: multiview_config::AudioRouting = toml::from_str(
        "sample_rate_hz = 48000\n\
         [[routes]]\ninput_id = \"a\"\nchannels = { kind = \"stereo\" }\ninclude_in_program_bus = true\n\
         [[routes]]\ninput_id = \"b\"\nchannels = { kind = \"stereo\" }\ninclude_in_program_bus = true\n",
    )
    .unwrap();
    let version = state.audio_routing.version();
    state.audio_routing.replace_if(version, routing).unwrap();
    state
}

struct Run {
    rig: Rig,
    handle: SwitcherControl,
    hook: rig::Hook,
    drive: multiview_engine::CompositorDrive<multiview_compositor::pipeline::Nv12Image>,
    state: AppState,
    recorder: TickRecorder,
    cursor: SamplerCursor,
    index: u64,
    projection: EngineProjection,
}

impl Run {
    fn new() -> Self {
        Self::with(&[dsk("dsk1", "gfx", None, 1)], &[])
    }

    fn with(
        dsks: &[multiview_config::DownstreamKeyerConfig],
        usks: &[multiview_config::UpstreamKeyerConfig],
    ) -> Self {
        let mut rig = Rig::new(&["a", "b", "gfx", "dark"]);
        // `dark` turns stale, reconnecting and no-signal in 2/4/6 ticks.
        rig.fast("dark");
        let (handle, hook, drive) = rig.build_usk(dsks, usks, 20.0, "a", "b");
        let state = app(
            &handle,
            &[
                ("a", "test"),
                ("b", "test"),
                ("gfx", "test"),
                ("dark", "test"),
            ],
        );
        Self {
            rig,
            handle,
            hook,
            drive,
            state,
            recorder: TickRecorder::new(),
            cursor: SamplerCursor::default(),
            index: 0,
            projection: Arc::new(|_| serde_json::Value::Null),
        }
    }

    /// One clock tick: fresh frames, the real hook and compositor, published.
    fn tick(&mut self) -> CompositedFrame {
        self.rig.publish("a", LUMA_A, self.index);
        self.rig.publish("b", LUMA_B, self.index);
        self.rig.publish("gfx", LUMA_FILL, self.index);
        let frame = step(&mut self.hook, &mut self.drive, self.index);
        self.publish(&frame);
        self.index += 1;
        frame
    }

    fn publish(&mut self, frame: &CompositedFrame) {
        let tick = self.recorder.record(frame);
        self.state
            .engine
            .publish_state(EngineStateSnapshot::new(tick, &self.projection));
    }

    fn sample(&mut self, now: Instant) -> TallyInputs {
        sample(&self.state, &mut self.cursor, now)
    }

    fn send(&self, verb: SwitcherVerb) {
        self.handle.try_send(cmd("op", verb)).unwrap();
    }
}

fn st(inputs: &TallyInputs, id: &str, now: Instant) -> (SourceTallyState, bool) {
    let t = derive(inputs, id, now);
    (t.state, t.audible)
}

#[test]
fn a_cut_moves_programme_and_the_audio_follows() {
    let mut run = Run::new();
    let now = Instant::now();
    run.tick();
    let s = run.sample(now);
    assert_eq!(st(&s, "a", now), (SourceTallyState::OnProgramme, true));
    assert_eq!(st(&s, "b", now), (SourceTallyState::OnPreview, false));
    assert_eq!(st(&s, "gfx", now), (SourceTallyState::NotUsed, false));
    run.send(SwitcherVerb::Cut);
    run.tick();
    run.tick();
    let s = run.sample(now);
    assert_eq!(st(&s, "b", now), (SourceTallyState::OnProgramme, true));
    assert_eq!(st(&s, "a", now), (SourceTallyState::OnPreview, false));
}

#[test]
fn a_mix_puts_the_incoming_source_on_from_its_first_drawn_frame() {
    let mut run = Run::new();
    let now = Instant::now();
    run.tick();
    let _ = run.sample(now);
    run.send(SwitcherVerb::Auto(FrameCount::try_from(4_u32).unwrap()));
    // Each tick sampled on its own: the first one with a weight shows b.
    let mut first = None;
    for _ in 0..6 {
        let frame = run.tick();
        let s = run.sample(now);
        let drawn = frame.drawn.contains("b");
        assert_eq!(
            st(&s, "b", now).0 == SourceTallyState::OnProgramme,
            drawn,
            "tick {}: the tally follows what was drawn",
            frame.tick.index
        );
        if drawn && first.is_none() {
            first = Some(frame.tick.index);
            // Heard over the whole fade, both ends.
            assert!(st(&s, "a", now).1 && st(&s, "b", now).1);
        }
    }
    assert!(first.is_some(), "the incoming picture was drawn");
    // Landed: a is off programme (no longer drawn), b on.
    let s = run.sample(now);
    assert_eq!(st(&s, "a", now).0, SourceTallyState::OnPreview);
}

#[test]
fn a_one_frame_appearance_between_samples_is_caught_and_held() {
    let mut run = Run::new();
    let board = SourceTallyBoard::new();
    let t0 = Instant::now();
    run.tick();
    let _ = board.publish(&run.sample(t0), t0);
    assert_eq!(board.get("gfx").state, SourceTallyState::NotUsed);
    // The DSK goes on for one tick and off again, between two samples.
    run.send(SwitcherVerb::KeyerCut { keyer: 0, on: true });
    let on = run.tick();
    assert!(on.drawn.keyer(0), "the real compositor drew the keyer");
    run.send(SwitcherVerb::KeyerCut {
        keyer: 0,
        on: false,
    });
    run.tick();
    run.tick();
    let t1 = t0 + Duration::from_millis(100);
    let _ = board.publish(&run.sample(t1), t1);
    assert_eq!(board.get("gfx").state, SourceTallyState::OnProgramme);
    assert_eq!(board.get("gfx").programmes, vec!["main"]);
    // Held until HOLD after it was last seen, then released.
    run.tick();
    let t2 = t1 + HOLD.checked_sub(Duration::from_millis(1)).unwrap();
    let _ = board.publish(&run.sample(t2), t2);
    assert_eq!(board.get("gfx").state, SourceTallyState::OnProgramme);
    run.tick();
    let t3 = t1 + HOLD;
    let _ = board.publish(&run.sample(t3), t3);
    assert_eq!(board.get("gfx").state, SourceTallyState::NotUsed);
}

#[test]
fn a_last_good_repeat_does_not_keep_the_engine_fresh() {
    let mut run = Run::new();
    let t0 = Instant::now();
    let frame = run.tick();
    assert_eq!(run.sample(t0).drawn.len(), 1);
    // The compositor stalls: the clock repeats the last good frame, and the
    // switcher stops applying ticks.
    let later = t0 + Duration::from_millis(600);
    let mut repeat = frame.clone();
    repeat.tick.index += 1;
    repeat.repeat = true;
    // A repeat re-emits an older picture: it does not advance the composed
    // tick (the switcher's applied tick, separately, does not move either).
    let mut probe = TickRecorder::new();
    assert_eq!(probe.record(&frame).composed_tick, frame.tick.index);
    assert_eq!(probe.record(&repeat).composed_tick, frame.tick.index);
    run.publish(&repeat);
    let s = run.sample(later);
    assert_eq!(st(&s, "a", later).0, SourceTallyState::Unknown);
}

#[test]
fn a_source_on_programme_whose_signal_is_lost_is_unknown() {
    let mut run = Run::new();
    let now = Instant::now();
    run.rig.publish("dark", 90, 0);
    run.tick();
    run.send(SwitcherVerb::SelectPreview(SourceRef::new("dark")));
    run.tick();
    run.send(SwitcherVerb::Cut);
    run.rig.publish("dark", 90, run.index);
    let frame = run.tick();
    let frame = if frame.drawn.contains("dark") {
        frame
    } else {
        run.rig.publish("dark", 90, run.index);
        run.tick()
    };
    assert!(frame.drawn.contains("dark"), "{:?}", frame.drawn);
    let s = run.sample(now);
    assert_eq!(st(&s, "dark", now), (SourceTallyState::OnProgramme, false));
    // No more frames: the slate replaces its picture.
    for _ in 0..8 {
        run.tick();
    }
    let s = run.sample(now);
    let t = derive(&s, "dark", now);
    assert_eq!(t.state, SourceTallyState::Unknown, "{:?}", s.drawn);
    assert!(!t.audible && t.programmes.is_empty());
}

#[test]
fn a_gap_in_the_drawn_history_reads_unknown_unless_drawn_now() {
    let mut run = Run::new();
    let now = Instant::now();
    run.tick();
    let _ = run.sample(now);
    // More drawn-set changes than the history holds, between two samples.
    for _ in 0..(multiview_control::state::DRAWN_HISTORY + 2) {
        run.send(SwitcherVerb::KeyerCut { keyer: 0, on: true });
        run.tick();
        run.send(SwitcherVerb::KeyerCut {
            keyer: 0,
            on: false,
        });
        run.tick();
    }
    let s = run.sample(now);
    assert!(s.gap);
    // a is drawn now: certain. b might have been drawn in a lost set.
    assert_eq!(st(&s, "a", now).0, SourceTallyState::OnProgramme);
    assert_eq!(st(&s, "b", now).0, SourceTallyState::Unknown);
}

/// Review finding 5 (keyers): a keyer on air whose fill has lost its signal
/// holds its last-good pair (`hold_last_good`); its contributor reads
/// `unknown` from `reconnecting` on, never `on_programme` and never
/// `not_used`. A stale fill is still its own picture: on programme. Through
/// the real hook, compositor and sampler, on a DSK and on a USK.
#[test]
fn a_keyer_whose_fill_is_lost_or_reconnecting_reads_unknown() {
    let mut dsk_cfg = dsk("dsk1", "dark", None, 1);
    dsk_cfg.loss = multiview_config::KeyerLossPolicy::HoldLastGood;
    let mut usk_cfg = usk("usk1", "dark", 1, None);
    usk_cfg.loss = multiview_config::KeyerLossPolicy::HoldLastGood;
    let usk_index = u8::try_from(multiview_engine::keyer::usk_slot(1).unwrap()).unwrap();
    for (name, mut run, keyer) in [
        ("dsk", Run::with(&[dsk_cfg], &[]), 0_u8),
        ("usk", Run::with(&[], &[usk_cfg]), usk_index),
    ] {
        let now = Instant::now();
        run.rig.publish("dark", 90, 0);
        run.tick();
        run.send(SwitcherVerb::KeyerCut { keyer, on: true });
        run.rig.publish("dark", 90, run.index);
        let frame = run.tick();
        assert!(frame.drawn.keyer(keyer), "{name}: on air {:?}", frame.drawn);
        let s = run.sample(now);
        assert_eq!(
            st(&s, "dark", now).0,
            SourceTallyState::OnProgramme,
            "{name}"
        );
        // No more fill frames: stale (2), reconnecting (4), no signal (6).
        let mut seen = Vec::new();
        for _ in 0..8 {
            let frame = run.tick();
            let state = run.rig.store("dark").state_at(frame.tick.pts);
            assert!(frame.drawn.keyer(keyer), "{name}: the held pair is drawn");
            let s = run.sample(now);
            let tally = derive(&s, "dark", now);
            let lost = matches!(
                state,
                multiview_core::traits::SourceState::Reconnecting
                    | multiview_core::traits::SourceState::NoSignal
            );
            if lost {
                assert_eq!(tally.state, SourceTallyState::Unknown, "{name} {state:?}");
                assert!(tally.programmes.is_empty() && !tally.audible);
            } else {
                assert_eq!(
                    tally.state,
                    SourceTallyState::OnProgramme,
                    "{name} {state:?}"
                );
            }
            seen.push(state);
        }
        for want in [
            multiview_core::traits::SourceState::Stale,
            multiview_core::traits::SourceState::Reconnecting,
            multiview_core::traits::SourceState::NoSignal,
        ] {
            assert!(seen.contains(&want), "{name}: {seen:?}");
        }
    }
}

/// Review finding 5a: a keyer engaged at a weight with no picture to draw
/// reports its fill and key as missing; the sampler resolves them through
/// the keyer definitions, so the contributor reads `unknown`, not
/// `not_used`. (The live hook only puts a keyer on air through the fresh
/// gate, so this frame is recorded directly.)
#[test]
fn a_keyer_engaged_with_nothing_to_draw_reports_its_sources_missing() {
    let mut run = Run::new();
    let now = Instant::now();
    let mut frame = run.tick();
    frame.drawn.keyers_missing = 1;
    frame.tick.index = run.index;
    run.publish(&frame);
    let s = run.sample(now);
    assert!(s.missing.contains("gfx"), "{:?}", s.missing);
    assert_eq!(st(&s, "gfx", now).0, SourceTallyState::Unknown);
    assert_eq!(st(&s, "a", now).0, SourceTallyState::OnProgramme);
}
