#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
//! Unit harness: a real `RenditionDispatcher`, fake encoders.

use super::*;
use crate::rendition_dispatch::{BindingConfig, DispatchConfig};
use multiview_compositor::pipeline::CanvasColor;
use std::sync::atomic::AtomicUsize;

const CADENCE: Rational = Rational::new(5, 1);

#[test]
fn formatted_source_grants_check_both_ends_of_the_window_and_each_live_owner() {
    use multiview_compositor::pipeline::history::PictureFormat;
    let mut x = harness(2, 6, None);
    let meter = Arc::new(FormattedMeter::default());
    x.r.add_base_tap(FormattedTap::new(&meter));
    x.r.publish_snapshot();
    let mut routes = (*x.h.snapshot()).clone();
    let tap = routes.outputs[0].formatted.clone();
    let canvas = Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap());
    let format = PictureFormat {
        width: 64,
        height: 32,
        color: canvas.color(),
        alpha: false,
    };
    let open = |range| tap.subscribe_source_delay(format, 2, usize::MAX, "cam", range);
    assert!(open(10..16).is_none(), "Program is not a fixed source");
    for indirect in ["layout:wall", "bus:program"] {
        routes.outputs[0].bus = format!("src:{indirect}");
        x.h.snapshot.store(Arc::new(routes.clone()));
        assert!(tap
            .subscribe_source_delay(format, 2, usize::MAX, indirect, 10..16)
            .is_none());
    }
    routes.outputs[0].bus = "src:cam".into();
    x.h.snapshot.store(Arc::new(routes.clone()));
    assert!(open(10..12).is_none(), "no authorized display tick");
    let (reader, grant) = open(10..16).unwrap();
    let (sibling, _other) = open(9..20).unwrap();
    for tick in 9..=14 {
        meter.record(&BakedTick {
            tick,
            canvas: canvas.clone(),
        });
        assert_eq!(
            reader.at(tick + 2).is_some(),
            (10..14).contains(&tick),
            "tick {tick}"
        );
        assert!(sibling.at(tick + 2).is_some());
    }
    assert!(reader.at(15).is_some());
    drop(grant);
    assert!(reader.at(15).is_none());
    assert!(sibling.at(15).is_some());
    routes.outputs[0].bus = "src:cam2".into();
    x.h.snapshot.store(Arc::new(routes));
    assert!(
        sibling.at(15).is_none(),
        "same worker and since tick but wrong owner"
    );
    assert!(open(10..20).is_none());
}

#[test]
fn formatted_open_respects_unallocated_layout_peak_and_landed_output_lifetime() {
    use multiview_compositor::pipeline::history::PictureFormat;
    let mut x = harness(2, 6, None);
    let meter = Arc::new(FormattedMeter::default());
    x.r.add_base_tap(FormattedTap::new(&meter));
    x.r.publish_snapshot();
    let mut routes = (*x.h.snapshot()).clone();
    let tap = routes.outputs[0].formatted.clone();
    let image = Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap());
    let format = PictureFormat {
        width: 64,
        height: 32,
        color: image.color(),
        alpha: false,
    };
    let bytes = 64 * 32 * 3 / 2 * 4;
    let subscribe = || tap.subscribe_delay(format, 2, bytes);
    let room = crate::routing_aux::MAX_HISTORY_BYTES - bytes;
    routes.history_writers = vec![("priming".into(), room + 1)];
    x.h.snapshot.store(Arc::new(routes.clone()));
    assert!(subscribe().is_none());
    routes.history_writers = vec![("priming".into(), room); 2];
    routes.drained_edits += 1;
    x.h.snapshot.store(Arc::new(routes.clone()));
    assert!(subscribe().is_none());
    routes.drained_edits -= 1;
    routes.outputs[0].since_tick = 71;
    x.h.snapshot.store(Arc::new(routes.clone()));
    assert!(subscribe().is_none());
    // Re-publish the original route to test the exact budget boundary.
    routes.outputs[0].since_tick = 0;
    x.h.snapshot.store(Arc::new(routes.clone()));
    let feed = subscribe().unwrap();
    let shared = subscribe().unwrap();
    let request = tap.request_picture().unwrap();
    meter.record(&BakedTick {
        tick: 70,
        canvas: image,
    });
    assert!(shared.at(72).is_some());
    assert!(request.picture().is_some());
    routes.outputs[0].since_tick = 71;
    x.h.snapshot.store(Arc::new(routes));
    assert!(feed.at(72).is_none());
    assert!(request.picture().is_none());
    drop(request);
    assert!(tap.request_picture().is_none());
    assert!(subscribe().is_none());
}

#[test]
fn history_plan_charges_shared_formatted_pool_once_until_readers_release() {
    use multiview_compositor::pipeline::history::PictureFormat;
    let mut x = harness(2, 6, None);
    let meter = Arc::new(FormattedMeter::default());
    x.r.add_base_tap(FormattedTap::new(&meter));
    x.r.publish_snapshot();
    let snapshot = x.h.snapshot();
    let image = Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap());
    let format = PictureFormat {
        width: 64,
        height: 32,
        color: image.color(),
        alpha: false,
    };
    let bytes = 64 * 32 * 3 / 2 * 4;
    let room = crate::routing_aux::MAX_HISTORY_BYTES - bytes;
    assert!(snapshot.outputs[0].formatted.1.is_some());
    assert!(snapshot.outputs[1].formatted.1.is_some());
    assert!(Arc::ptr_eq(&x.h.formatted_history, &x.r.formatted_history));
    assert_eq!(x.h.formatted_history.used(), 0);
    let a = snapshot.outputs[0]
        .formatted
        .subscribe_delay(format, 2, bytes)
        .unwrap();
    let b = snapshot.outputs[1]
        .formatted
        .subscribe_delay(format, 2, bytes)
        .unwrap();
    assert_eq!(x.h.formatted_history.used(), bytes);
    assert!(x.h.history_take_fits(&[("wall", room)]));
    assert!(!x.h.history_take_fits(&[("wall", room + 1)]));
    meter.record(&BakedTick {
        tick: 70,
        canvas: image,
    });
    let held = b.at(72).unwrap();
    drop((a, b, meter));
    assert_eq!(x.h.formatted_history.used(), bytes);
    assert!(!x.h.history_take_fits(&[("wall", room + 1)]));
    drop(held);
    assert_eq!(x.h.formatted_history.used(), 0);
    assert!(x.h.history_take_fits(&[("wall", room + 1)]));
}

#[test]
fn formatted_delay_survives_one_indefinitely_held_old_picture() {
    use multiview_compositor::pipeline::history::PictureFormat;
    let meter = Arc::new(FormattedMeter::default());
    let mut image = Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap());
    let format = PictureFormat {
        width: 64,
        height: 32,
        color: image.color(),
        alpha: false,
    };
    let bytes = 64 * 32 * 3 / 2 * 4;
    let feed = FormattedTap::new(&meter)
        .subscribe_delay(format, 2, bytes)
        .unwrap();
    let mut held = None;
    for tick in 0..10_000 {
        Arc::get_mut(&mut image)
            .unwrap()
            .planes_mut()
            .0
            .fill(u8::try_from(tick % 200).unwrap());
        meter.record(&BakedTick {
            tick,
            canvas: image.clone(),
        });
        if tick >= 2 {
            let frame = feed.at(tick).unwrap();
            assert_eq!(u64::from(frame.y_plane()[0]), (tick - 2) % 200);
            if tick == 2 {
                held = Some(frame);
            }
        }
    }
    assert_eq!(held.unwrap().y_plane()[0], 0);
    assert_eq!(feed.work().unwrap().exhausted, 0);
    assert_eq!(feed.work().unwrap().reserved_bytes, bytes);
}

#[test]
fn formatted_delay_is_exact_shared_and_does_not_pin_the_producer() {
    use multiview_compositor::pipeline::history::PictureFormat;
    let meter = Arc::new(FormattedMeter::default());
    let tap = FormattedTap::new(&meter);
    let mut image = Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap());
    let format = PictureFormat {
        width: 64,
        height: 32,
        color: image.color(),
        alpha: false,
    };
    let bytes = 64 * 32 * 3 / 2 * 4;
    assert!(tap.subscribe_delay(format, 0, bytes).is_none());
    assert!(tap.subscribe_delay(format, 2, bytes - 1).is_none());
    let feed = tap.subscribe_delay(format, 2, bytes).unwrap();
    let sibling = tap.clone().subscribe_delay(format, 2, bytes).unwrap();
    assert!(tap.subscribe_delay(format, 1, bytes).is_none());
    let mut held = Vec::new();
    for tick in 0..10_000 {
        Arc::get_mut(&mut image)
            .unwrap()
            .planes_mut()
            .0
            .fill(u8::try_from(tick % 200).unwrap());
        meter.record(&BakedTick {
            tick,
            canvas: image.clone(),
        });
        assert_eq!(Arc::strong_count(&image), 1);
        if tick < 2 {
            assert!(feed.at(tick).is_none());
            continue;
        }
        if tick < 6 {
            let frame = feed.at(tick).unwrap();
            assert_eq!(u64::from(frame.y_plane()[0]), tick - 2);
            assert!(Arc::ptr_eq(&frame, &sibling.at(tick).unwrap()));
            held.push(frame);
        } else {
            assert!(feed.at(tick).is_none());
        }
    }
    assert!(feed.work().unwrap().exhausted > 0);
    assert_eq!(feed.work().unwrap().reserved_bytes, bytes);
    drop(held);
    meter.record(&BakedTick {
        tick: 10_000,
        canvas: image,
    });
    assert!(feed.at(10_001).is_none());
    assert!(feed.at(10_002).is_some());
    drop(meter);
    assert!(feed.at(10_002).is_none());
}

#[test]
fn formatted_picture_request_borrows_one_submission_without_pinning_the_ring_at_idle() {
    let meter = Arc::new(FormattedMeter::default());
    let tap = FormattedTap::new(&meter);
    let first = BakedTick {
        tick: 17,
        canvas: Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap()),
    };
    let second = BakedTick {
        tick: 18,
        canvas: Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap()),
    };
    meter.record(&first);
    assert_eq!(Arc::strong_count(&first.canvas), 1);
    drop(tap.request_picture().unwrap());
    let request = tap.request_picture().unwrap();
    assert!(request.picture().is_none());
    assert!(tap.clone().request_picture().is_none());
    meter.record(&second);
    for tick in 19..10_019 {
        meter.record(&BakedTick {
            tick,
            canvas: first.canvas.clone(),
        });
    }
    let (tick, picture) = request.picture().unwrap();
    assert_eq!(tick, 18);
    assert!(std::ptr::eq(picture, second.canvas.as_ref()));
    assert_eq!(tap.sample().unwrap().tick, 10_018);
    assert_eq!(Arc::strong_count(&first.canvas), 1);
    assert!(tap.request_picture().is_none());
    drop(request);
    assert_eq!(Arc::strong_count(&second.canvas), 1);
    let pending = tap.request_picture().unwrap();
    drop(meter);
    assert!(pending.picture().is_none());
    assert!(tap.request_picture().is_none());
}

/// A fake live encoder: one packet per tick, keyframe when forced or first.
struct FakeEnc {
    forced: bool,
    encoded: Arc<AtomicUsize>,
}

fn pkt(tick: u64, key: bool) -> EncodedPacket {
    use ffmpeg_next::codec::packet::{Flags, Packet};
    let mut raw = if key {
        let mut b = vec![0_u8; 77];
        b[..6].copy_from_slice(&[0, 0, 0, 1, 0x65, 0x88]);
        Packet::copy(&b)
    } else {
        Packet::new(8)
    };
    let t = i64::try_from(tick).unwrap();
    raw.set_pts(Some(t));
    raw.set_dts(Some(t));
    if key {
        raw.set_flags(Flags::KEY);
    }
    EncodedPacket::with_kind(raw, multiview_ffmpeg::StreamKind::Video)
}

impl VideoEncodeWorker for FakeEnc {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        self.encoded.fetch_add(1, Ordering::Relaxed);
        let key = std::mem::take(&mut self.forced);
        Ok(vec![pkt(item.tick, key)])
    }
    fn reorder_bound(&self) -> ReorderBound {
        ReorderBound::NoReorder
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        Ok(Vec::new())
    }
    fn force_keyframe(&mut self) {
        self.forced = true;
    }
}

impl LiveEncoder for FakeEnc {
    fn start_at(&mut self, _t0: u64) {
        self.forced = true;
    }
    fn time_base(&self) -> Rational {
        Rational::new(1, 5)
    }
    fn move_gate(&self) -> MoveGate {
        Box::new(|p| p.is_keyframe() && p.len() == 77)
    }
}

fn canvas() -> Arc<Nv12Image> {
    Arc::new(Nv12Image::solid(16, 16, 16, 128, 128, CanvasColor::default().output_tag()).unwrap())
}

#[test]
fn gap_fill_encodes_missing_ticks_and_fails_beyond_the_bound() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let mut w = GapFill {
        inner: Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        }),
        force_at: Arc::new(AtomicU64::new(NO_FORCE)),
        next: None,
        last: None,
    };
    let out = w
        .encode(BakedTick {
            tick: 10,
            canvas: canvas(),
        })
        .unwrap();
    assert_eq!(out.len(), 1);
    let out = w
        .encode(BakedTick {
            tick: 14,
            canvas: canvas(),
        })
        .unwrap();
    let ticks: Vec<_> = out.iter().filter_map(EncodedPacket::pts).collect();
    assert_eq!(
        ticks,
        vec![11, 12, 13, 14],
        "consecutive ticks to the encoder"
    );
    assert!(w
        .encode(BakedTick {
            tick: 14 + MAX_GAP_FILL_TICKS + 2,
            canvas: canvas()
        })
        .is_err());
}

#[test]
fn force_at_requests_one_keyframe_at_or_after_the_tick() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let (mut w, cell) = ForceAt::new(Box::new(FakeEnc {
        forced: false,
        encoded,
    }));
    cell.store(3, Ordering::Release);
    let keys: Vec<bool> = (0..6)
        .map(|t| {
            w.encode(BakedTick {
                tick: t,
                canvas: canvas(),
            })
            .unwrap()[0]
                .is_keyframe()
        })
        .collect();
    assert_eq!(keys, vec![false, false, false, true, false, false]);
}

fn dispatcher(outputs: usize) -> RenditionDispatcher {
    dispatcher_following(outputs, &[])
}

/// [`dispatcher`] whose outputs `follows[i].0` follow `follows[i].1`.
fn dispatcher_following(outputs: usize, follows: &[(usize, usize)]) -> RenditionDispatcher {
    // Followers read their own settings' base key (1: the HEVC rendition of
    // Program), never their parent's.
    let keys = if follows.is_empty() { 1 } else { 2 };
    RenditionDispatcher::new(DispatchConfig {
        video_count: keys,
        audio_count: 0,
        video_time_base: vec![DtsTimeBase { num: 1, den: 5 }; keys],
        audio_time_base: Vec::new(),
        bindings: (0..outputs)
            .map(|i| BindingConfig {
                output_index: i,
                video_key: Some(usize::from(follows.iter().any(|(f, _)| *f == i))),
                audio_tracks: Vec::new(),
                program_stage: 0,
                inband_parameter_changes_ok: true,
                follows: follows.iter().find(|(f, _)| *f == i).map(|(_, p)| *p),
            })
            .collect(),
        first_tick: 0,
        cadence: CADENCE,
        video_move_gates: (0..keys)
            .map(|_| -> Option<MoveGate> { Some(Box::new(|p: &EncodedPacket| p.is_keyframe())) })
            .collect(),
    })
    .unwrap()
}

fn router(
    outputs: usize,
    _max: usize,
    open: OpenFn,
) -> (OutputRouter, OutputRoutingHandle, AuxWiring) {
    let wiring = || AuxWiring {
        feeds: Arc::new(SwapCell::from_pointee(Vec::new())),
        active: Arc::new(AtomicBool::new(false)),
        failed: Arc::new(AtomicBool::new(false)),
        dropped: Arc::new(AtomicU64::new(0)),
        sent: Arc::new(AtomicU64::new(0)),
        stores: Arc::new(|_: &str| None),
        preview_selection: None,
        halved: Arc::new(AtomicBool::new(false)),
        sizing: None,
        source_sizing: None,
    };
    let aux = wiring();
    let mirror = AuxWiring {
        feeds: Arc::clone(&aux.feeds),
        active: Arc::clone(&aux.active),
        failed: Arc::clone(&aux.failed),
        dropped: Arc::clone(&aux.dropped),
        sent: Arc::clone(&aux.sent),
        stores: Arc::clone(&aux.stores),
        preview_selection: None,
        halved: Arc::new(AtomicBool::new(false)),
        sizing: None,
        source_sizing: None,
    };
    let (r, h) = OutputRouter::new(
        RouterConfig {
            cadence: CADENCE,
            gop: 5,
            base_keys: vec![0; outputs],
            base_force: vec![Arc::new(AtomicU64::new(NO_FORCE))],
            has_preview: false,
            formats: Vec::new(),
            max_aux_canvases: DEFAULT_MAX_AUX_CANVASES,
            boot_retry: BootRetryPolicy::default(),
            live_reset: Vec::new(),
            passthrough: Vec::new(),
            follows: Vec::new(),
        },
        aux,
        open,
    )
    .unwrap();
    (r, h, mirror)
}

struct NoDelivery;
impl WindowDelivery for NoDelivery {
    fn offer_window(
        &mut self,
        _o: usize,
        _g: u64,
        _p: Vec<EncodedPacket>,
        _s: std::time::Duration,
        _n: Instant,
    ) -> Result<(), multiview_output::batch::EmissionError> {
        Ok(())
    }
    fn report_loss(&mut self, _o: usize, _r: multiview_output::batch::OfferError) {}
    fn mark_discontinuity(&mut self, _o: usize, _r: multiview_output::batch::OfferError) {}
    fn take_discontinuity(&mut self, _o: usize) -> Option<multiview_output::batch::Discontinuity> {
        None
    }
    fn generation(&self, _o: usize) -> u64 {
        0
    }
    fn statuses(&self) -> Vec<crate::binding_delivery::BindingStatus> {
        Vec::new()
    }
    fn finish(&mut self) {}
    fn abort(&mut self) {}
}

fn take(op: &str, output: usize, bus: PictureBus) -> OutputTake {
    OutputTake {
        operation_id: op.to_owned(),
        output_index: output,
        bus: Some(bus),
        audio: None,
        principal: "p".to_owned(),
    }
}

#[test]
fn no_take_means_no_aux_activity_and_no_outcomes() {
    let (mut r, h, aux) = router(
        2,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let mut d = dispatcher(2);
    for t in 0..10 {
        r.on_tick(t, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
            .unwrap();
    }
    assert!(
        !aux.active.load(Ordering::Acquire),
        "clock gate stays closed"
    );
    assert!(h.outcomes().unwrap().try_recv().is_err());
    assert_eq!(d.video_key_count(), 1, "no encoder opened");
}

#[test]
fn unroutable_and_unfresh_takes_are_refused_and_the_mailbox_bounds_floods() {
    let (mut r, h, aux) = router(
        2,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let outcomes = h.outcomes().unwrap();
    let mut d = dispatcher(2);
    h.try_take(take("bad", 9, PictureBus::Program)).unwrap();
    h.try_take(take("pvw", 0, PictureBus::Preview)).unwrap();
    h.try_take(take("src", 1, PictureBus::Source("cam".to_owned())))
        .unwrap();
    r.on_tick(0, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
        .unwrap();
    let first: Vec<_> = outcomes
        .try_iter()
        .map(|o| (o.operation_id, o.outcome))
        .collect();
    assert_eq!(
        first,
        vec![
            (
                "bad".to_owned(),
                TakeResult::Refused(RefuseReason::Unroutable)
            ),
            (
                "pvw".to_owned(),
                TakeResult::Refused(RefuseReason::Unroutable)
            ),
        ]
    );
    assert!(
        aux.active.load(Ordering::Acquire),
        "a pending source take activates aux"
    );
    for t in 1..=TAKE_PRIME_DEADLINE_TICKS {
        r.on_tick(t, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
            .unwrap();
    }
    let late: Vec<_> = outcomes.try_iter().map(|o| (o.tick, o.outcome)).collect();
    assert_eq!(
        late,
        vec![(
            TAKE_PRIME_DEADLINE_TICKS,
            TakeResult::Refused(RefuseReason::FeedNotFresh)
        )]
    );
    assert_eq!(d.binding_video_key(1), Some(0), "output kept its feed");
    assert!(
        !aux.active.load(Ordering::Acquire),
        "gate closes when nothing is routed"
    );
    // Flood: the mailbox holds 64; the 65th is busy.
    let accepted = (0..1000)
        .filter(|i| {
            h.try_take(take(&i.to_string(), i % 2, PictureBus::Program))
                .is_ok()
        })
        .count();
    assert_eq!(accepted, TAKE_MAILBOX);
    r.on_tick(100, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
        .unwrap();
    let applied = outcomes
        .try_iter()
        .filter(|o| o.outcome == TakeResult::Applied)
        .count();
    assert_eq!(applied, 2, "at most one effective take per output per tick");
}

/// Records each delivered window: (output, [(pts, keyframe-with-params)]).
/// Audio packets are recorded apart, per output (routed-audio tests).
#[derive(Default)]
struct Rec {
    windows: Vec<(usize, Vec<(i64, bool)>)>,
    audio: Vec<(usize, EncodedPacket)>,
    /// Per delivered window: (output, its video packets' DTS) (#344 D2b).
    dts: Vec<(usize, Vec<i64>)>,
    /// Losses / discontinuities signalled, per output (#344 D2b).
    losses: Vec<usize>,
}
impl WindowDelivery for Rec {
    fn offer_window(
        &mut self,
        o: usize,
        _g: u64,
        p: Vec<EncodedPacket>,
        _s: std::time::Duration,
        _n: Instant,
    ) -> Result<(), multiview_output::batch::EmissionError> {
        let v = p
            .iter()
            .filter(|p| p.kind() == multiview_ffmpeg::StreamKind::Video)
            .map(|p| (p.pts().unwrap_or(-1), p.is_keyframe() && p.len() == 77))
            .collect();
        for a in p
            .iter()
            .filter(|p| p.kind() == multiview_ffmpeg::StreamKind::Audio)
        {
            self.audio.push((o, a.clone_shared_ref().unwrap()));
        }
        let d = p
            .iter()
            .filter(|p| p.kind() == multiview_ffmpeg::StreamKind::Video)
            .map(|p| p.dts().unwrap_or(i64::MIN))
            .collect();
        self.dts.push((o, d));
        self.windows.push((o, v));
        Ok(())
    }
    fn report_loss(&mut self, o: usize, _r: multiview_output::batch::OfferError) {
        self.losses.push(o);
    }
    fn mark_discontinuity(&mut self, o: usize, _r: multiview_output::batch::OfferError) {
        self.losses.push(o);
    }
    fn take_discontinuity(&mut self, _o: usize) -> Option<multiview_output::batch::Discontinuity> {
        None
    }
    fn generation(&self, _o: usize) -> u64 {
        0
    }
    fn statuses(&self) -> Vec<crate::binding_delivery::BindingStatus> {
        Vec::new()
    }
    fn finish(&mut self) {}
    fn abort(&mut self) {}
}

const TICK_NS: i128 = 200_000_000;

/// How long one harness tick waits, at most, for the router's encode
/// threads to finish what they were handed (#461).
const SETTLE_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// The harness's stand-in for the tick period (#461, #369, #408, #413, #432,
/// #444, #446). The harness drives the router by tick count, as fast as it
/// can, while every live video worker and private audio bus encodes on its
/// own thread in wall time. In the product a worker has a whole tick period
/// (40 ms at 25 fps, 200 ms at this harness's 5 fps) to encode; a fixed
/// 2-3 ms harness sleep gave it ~1% of that, so on a loaded host a healthy
/// worker fell several ticks behind and the dispatcher refused its move
/// (`EncoderNotReady`) or failed its stage: the test measured the host, not
/// the router.
///
/// Wait until every worker has processed every item it accepted, bounded by
/// `bound` of wall time. A worker that makes no progress within the bound
/// (a test's deliberately wedged or blocked encoder) is marked stuck at its
/// count and never waited on again until it moves, so a wedge costs one
/// bound per test, not one per tick. Waits only on worker threads, never on
/// the router: the router's own non-blocking contract is unchanged and still
/// timed by the tests.
fn settle_workers(r: &OutputRouter, bound: std::time::Duration) {
    let workers = r.worker_progress();
    let waiting = |p: &crate::rendition_workers::WorkerProgress| {
        p.behind() && p.stuck_at.load(Ordering::Acquire) != p.done.load(Ordering::Acquire) + 1
    };
    let deadline = Instant::now() + bound;
    while workers.iter().any(|p| waiting(p)) {
        if Instant::now() >= deadline {
            for p in workers.iter().filter(|p| waiting(p)) {
                p.stuck_at
                    .store(p.done.load(Ordering::Acquire) + 1, Ordering::Release);
            }
            return;
        }
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
}

/// No router call may cost this much: work plus waits, the bound before
/// #501, now without host preemption.
const ROUTER_COST_BOUND: std::time::Duration = std::time::Duration::from_millis(50);
/// Nor run this long on a CPU (a healthy call uses ~1 ms in a debug build).
const ROUTER_CPU_BOUND: std::time::Duration = std::time::Duration::from_millis(20);

/// The router's cost over a span of calls (maxima per call).
#[derive(Clone, Copy, Debug, Default)]
struct RouterCost {
    /// Largest upper bound on one call's own cost: its work plus its waits
    /// (sleep, park, join, lock), without host preemption.
    cost: std::time::Duration,
    /// Largest on-CPU delta over one call: an extra cap only, accurate to one
    /// scheduler tick (a running thread's own runtime is folded in at ticks).
    on_cpu: std::time::Duration,
    /// Calls over a bound only by the wall time of the harness's own
    /// rejected after-call reads ([`ThreadTimes::tight_after`]): the
    /// accounting is inconclusive for them, so they fail the test as such,
    /// never as a router verdict, and never pass.
    inconclusive: u64,
}

impl RouterCost {
    /// Fold in one call, whose rejected after-call reads took `retakes` of
    /// wall time (included in its cost: an upper bound stays one).
    fn add(&mut self, call: Self, retakes: std::time::Duration) {
        let over = call.cost >= ROUTER_COST_BOUND || call.on_cpu >= ROUTER_CPU_BOUND;
        let over_without_retakes = call.cost.saturating_sub(retakes) >= ROUTER_COST_BOUND
            || call.on_cpu.saturating_sub(retakes) >= ROUTER_CPU_BOUND;
        if over && !over_without_retakes {
            self.inconclusive += 1;
            return;
        }
        self.cost = self.cost.max(call.cost);
        self.on_cpu = self.on_cpu.max(call.on_cpu);
        self.inconclusive += call.inconclusive;
    }

    /// Upper bounds on the cost of the one router call made between samples
    /// `before` (taken at or after wall instant `wa`) and `after` (taken at
    /// or before `wd`) (#501 reviews R2-R7).
    ///
    /// A thread's wall time is on-CPU + preempted + blocked. Both samples lie
    /// inside `wa..wd`, so their run-delay delta is preemption inside that
    /// interval, and `(wd - wa) - Δrun_delay` is its on-CPU plus blocked time
    /// plus only the preemption between `wa` and the first sample and between
    /// the second sample and `wd`. That is at least the call's work plus
    /// waits whatever the host does (sound: a wait can never hide). It is
    /// more by at most [`SAMPLE_WINDOW`] per side plus the reads' own CPU
    /// time (~20 us each, retakes included): [`ThreadTimes::tight`] retakes
    /// a read until it is that tight, or fails as inconclusive, so host
    /// preemption cannot flake it either. Off Linux the wall time counts.
    fn of(
        before: Option<ThreadTimes>,
        after: Option<ThreadTimes>,
        wa: Instant,
        wd: Instant,
    ) -> Self {
        let span = wd - wa;
        let (Some(b), Some(a)) = (before, after) else {
            return Self {
                cost: span,
                on_cpu: span,
                inconclusive: 0,
            };
        };
        Self {
            cost: span.saturating_sub(a.queued.saturating_sub(b.queued)),
            on_cpu: a.on_cpu.saturating_sub(b.on_cpu),
            inconclusive: 0,
        }
    }
}

/// How long one sample read's wall window may take to count as tight (a
/// healthy read is ~20 us); [`ThreadTimes::tight`] retakes it until it is.
const SAMPLE_WINDOW: std::time::Duration = std::time::Duration::from_micros(100);

/// How long [`ThreadTimes::tight`] keeps retaking a read before it reports
/// the accounting inconclusive (a panic naming it): a non-tight sample is
/// never used as if it were tight. Reaching it takes the host stalling every
/// ~20 us read by over 100 us for this long.
const SAMPLE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// The failure when no tight sample can be taken: the measurement is
/// inconclusive, which is reported, never taken as a pass or a router cost.
const INCONCLUSIVE: &str = "scheduler accounting inconclusive: every /proc/thread-self/schedstat read stalled > 100 us for 10 s";

/// One sample of the calling thread's scheduler accounting (Linux,
/// `/proc/thread-self/schedstat`: field 1 on-CPU ns, current to the last
/// scheduler tick; field 2 `sched_info` run delay ns, i.e. time runnable but
/// preempted, exact for every wait that has ended, which all have while the
/// thread reads it; kept whether or not the `kernel.sched_schedstats`
/// sysctl is on).
#[derive(Clone, Copy)]
struct ThreadTimes {
    on_cpu: std::time::Duration,
    queued: std::time::Duration,
}

impl ThreadTimes {
    /// `None` off Linux or when unreadable.
    fn sample() -> Option<Self> {
        let stat = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
        let mut fields = stat.split_whitespace();
        let on_cpu = fields.next()?.parse::<u64>().ok()?;
        let queued = fields.next()?.parse::<u64>().ok()?;
        Some(Self {
            on_cpu: std::time::Duration::from_nanos(on_cpu),
            queued: std::time::Duration::from_nanos(queued),
        })
    }

    /// A sample taken within [`SAMPLE_WINDOW`] after the returned wall
    /// instant (retaken while the host stalls the read; nothing else runs).
    /// `None` off Linux.
    fn tight() -> (Instant, Option<Self>) {
        let deadline = Instant::now() + SAMPLE_DEADLINE;
        loop {
            let at = Instant::now();
            let sample = Self::sample();
            if sample.is_none() || at.elapsed() < SAMPLE_WINDOW {
                return (at, sample);
            }
            assert!(Instant::now() < deadline, "{INCONCLUSIVE}");
        }
    }

    /// A sample taken within [`SAMPLE_WINDOW`] before the returned wall
    /// instant, and the wall time spent in rejected reads before it. Each
    /// retake moves both later and stays inside the measured span, so it is
    /// charged to the call (the cost stays an upper bound) and reported, so
    /// a violation that only the retakes explain is classified inconclusive
    /// ([`RouterCost::add`]).
    fn tight_after() -> (Option<Self>, Instant, std::time::Duration) {
        let started = Instant::now();
        let deadline = started + SAMPLE_DEADLINE;
        loop {
            let from = Instant::now();
            let sample = Self::sample();
            let at = Instant::now();
            if sample.is_none() || at - from < SAMPLE_WINDOW {
                return (sample, at, from - started);
            }
            assert!(Instant::now() < deadline, "{INCONCLUSIVE}");
        }
    }
}

fn pts(t: u64) -> MediaTime {
    MediaTime::from_nanos(i64::try_from(t).unwrap() * 200_000_000)
}

struct Harness {
    r: OutputRouter,
    h: OutputRoutingHandle,
    d: RenditionDispatcher,
    rec: Rec,
    store: Arc<TileStore<Nv12Image>>,
    failed: Arc<AtomicBool>,
    outcomes: Receiver<TakeOutcome>,
    aux_publishes: bool,
    encoded: Arc<AtomicUsize>,
    store2: Arc<TileStore<Nv12Image>>,
    store3: Arc<TileStore<Nv12Image>>,
    base_force: Arc<AtomicU64>,
    live: bool,
    max_router: std::time::Duration,
    /// The router calls' own cost, never host preemption (see
    /// [`RouterCost::of`]).
    router_cost: RouterCost,
    /// The pre-bake canvas handed to `publish_clean` per tick (kept alive so
    /// pointer identity is meaningful).
    clean: Vec<(u64, Arc<Nv12Image>)>,
    /// The clock's aux send gate and sent-tick counter.
    aux_active: Arc<AtomicBool>,
    aux_sent: Arc<AtomicU64>,
    /// Per-tick wall-clock bound of [`settle_workers`].
    settle: std::time::Duration,
    /// Base video keys the harness feeds each tick.
    base_keys: usize,
}

fn harness(outputs: usize, max: usize, open: Option<OpenFn>) -> Harness {
    harness_with(outputs, max, open, false)
}

fn harness_with(outputs: usize, max: usize, open: Option<OpenFn>, has_preview: bool) -> Harness {
    harness_full(outputs, max, open, has_preview, None, Vec::new(), None)
}

/// A harness whose outputs `follows[i].0` are cast HEVC followers of
/// `follows[i].1` (design F1/F3).
fn harness_following(outputs: usize, max: usize, follows: &[(usize, usize)]) -> Harness {
    let mut x = harness_inner(outputs, max, None, false, None, Vec::new(), None, follows);
    x.d = dispatcher_following(outputs, follows);
    x
}

/// [`harness_with`] plus the passthrough wiring (#344 D2b).
fn harness_full(
    outputs: usize,
    max: usize,
    open: Option<OpenFn>,
    has_preview: bool,
    pass: Option<PassHooks>,
    eligibility: Vec<PassEligibility>,
    reformat: Option<ReformatOpenFn>,
) -> Harness {
    harness_inner(
        outputs,
        max,
        open,
        has_preview,
        pass,
        eligibility,
        reformat,
        &[],
    )
}

#[allow(clippy::too_many_arguments)] // One test-harness constructor.
fn harness_inner(
    outputs: usize,
    _max: usize,
    open: Option<OpenFn>,
    has_preview: bool,
    pass: Option<PassHooks>,
    eligibility: Vec<PassEligibility>,
    reformat: Option<ReformatOpenFn>,
    follows: &[(usize, usize)],
) -> Harness {
    let live_reset = vec![reformat.is_some(); outputs];
    let store = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
    let store2 = Arc::new(TileStore::<Nv12Image>::with_defaults("cam2"));
    let store3 = Arc::new(TileStore::<Nv12Image>::with_defaults("cam3"));
    let lookup = Arc::clone(&store);
    let lookup2 = Arc::clone(&store2);
    let lookup3 = Arc::clone(&store3);
    let base_force = Arc::new(AtomicU64::new(NO_FORCE));
    let failed = Arc::new(AtomicBool::new(false));
    let encoded = Arc::new(AtomicUsize::new(0));
    let enc2 = Arc::clone(&encoded);
    let aux_active = Arc::new(AtomicBool::new(false));
    let aux_sent = Arc::new(AtomicU64::new(0));
    let open = open.unwrap_or_else(|| {
        Box::new(move |_| {
            let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
                forced: false,
                encoded: Arc::clone(&enc2),
            });
            Ok(enc)
        })
    });
    let mut open = open;
    let (r, h) = OutputRouter::new_with_passthrough(
        RouterConfig {
            cadence: CADENCE,
            gop: 5,
            base_keys: (0..outputs)
                .map(|i| usize::from(follows.iter().any(|(f, _)| *f == i)))
                .collect(),
            // One cell per base key (a longer list would shadow a dynamic
            // key's own force cell in `request_idr`).
            base_force: if follows.is_empty() {
                vec![Arc::clone(&base_force)]
            } else {
                vec![Arc::clone(&base_force), Arc::clone(&base_force)]
            },
            has_preview,
            formats: Vec::new(),
            max_aux_canvases: DEFAULT_MAX_AUX_CANVASES,
            boot_retry: BootRetryPolicy::default(),
            live_reset,
            passthrough: eligibility,
            follows: (0..outputs)
                .map(|i| follows.iter().find(|(f, _)| *f == i).map(|(_, p)| *p))
                .collect(),
        },
        AuxWiring {
            feeds: Arc::new(SwapCell::from_pointee(Vec::new())),
            active: Arc::clone(&aux_active),
            failed: Arc::clone(&failed),
            dropped: Arc::new(AtomicU64::new(0)),
            sent: Arc::clone(&aux_sent),
            stores: Arc::new(move |id: &str| match id {
                "cam" => Some(Arc::clone(&lookup)),
                "cam2" => Some(Arc::clone(&lookup2)),
                "cam3" => Some(Arc::clone(&lookup3)),
                _ => None,
            }),
            preview_selection: None,
            halved: Arc::new(AtomicBool::new(false)),
            sizing: None,
            source_sizing: None,
        },
        Box::new(move |settings, _bus| open(settings)),
        reformat,
        pass,
    )
    .unwrap();
    let outcomes = h.outcomes().unwrap();
    Harness {
        r,
        h,
        d: dispatcher(outputs),
        rec: Rec::default(),
        store,
        store3,
        failed,
        outcomes,
        aux_publishes: true,
        encoded,
        store2,
        base_force,
        live: true,
        max_router: std::time::Duration::ZERO,
        router_cost: RouterCost::default(),
        clean: Vec::new(),
        aux_active,
        aux_sent,
        settle: SETTLE_BOUND,
        base_keys: if follows.is_empty() { 1 } else { 2 },
    }
}

#[test]
fn shared_dynamic_feed_holds_once_per_tick_and_rejects_future_samples() {
    let mut x = harness(2, 6, None);
    x.h.try_take(take("source", 1, src())).unwrap();
    let (_, now) = apply(&mut x, 0, "source");
    let slot = x.r.slot(&src()).unwrap();
    let live = Arc::new(AtomicUsize::new(0));
    inject(&mut x.r, &mut x.d, src(), Counted::boxed(&live, 0));
    x.tick(now);
    x.aux_publishes = false;
    x.tick(now + 1);
    assert_eq!(x.r.health[&(src(), None)].held, 1, "one bus, not two keys");
    let future = canvas();
    slot.latest
        .store(Some(Arc::new(crate::routing_aux::AuxFrame {
            tick: now + 3,
            generation: 1,
            frame: future.clone(),
        })));
    assert!(!x.r.slot_fresh(&(src(), None), now + 2));
    x.tick(now + 2);
    assert_eq!(x.r.health[&(src(), None)].held, 2);
    assert_eq!(x.r.dynamic.len(), 2);
    for key in &x.r.dynamic {
        assert!(!Arc::ptr_eq(key.last_fed.as_ref().unwrap(), &future));
    }
    x.tick(now + 3);
    assert_eq!(x.r.health[&(src(), None)].held, 0);
    for key in &x.r.dynamic {
        assert!(Arc::ptr_eq(key.last_fed.as_ref().unwrap(), &future));
    }
}

impl Harness {
    /// One Program tick, in the pipeline's order: live events, base events
    /// (the base encoder emits tick t-1's packets one iteration later),
    /// router, then the base workers are offered frame t.
    fn tick(&mut self, t: u64) {
        self.r
            .drain_live_events(&mut self.d, &mut self.rec)
            .unwrap();
        if let Some(prev) = t.checked_sub(1) {
            let ns = i128::from(prev + 1) * TICK_NS;
            let forced = take_force(&self.base_force, prev);
            for key_index in 0..self.base_keys {
                self.d
                    .dispatch(
                        DispatchEvent::Video {
                            key_index,
                            tick: prev,
                            timebase: Rational::new(1, 5),
                            packets: vec![pkt(prev, forced || prev % 5 == 0)],
                            watermark: Some(crate::rendition_workers::DtsWatermark {
                                complete_before_ns: ns,
                            }),
                        },
                        Instant::now(),
                        &mut self.rec,
                    )
                    .unwrap();
            }
        }
        let frame = Nv12Image::solid(16, 16, 16, 128, 128, CanvasColor::default().output_tag());
        for store in [&self.store, &self.store2, &self.store3] {
            if self.live {
                store.publish(frame.clone().unwrap(), pts(t));
            }
        }
        if self.aux_publishes {
            for bus in [
                src(),
                PictureBus::Source("cam2".to_owned()),
                PictureBus::Source("cam3".to_owned()),
            ] {
                if let Some(slot) = self.r.slot(&bus) {
                    slot.latest
                        .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                            tick: t,
                            generation: 1,
                            frame: canvas(),
                        })));
                }
                // #342: feeds at an output format (none without formats).
                for (feed_bus, format) in self.r.feed_keys() {
                    let Some(format) = format.filter(|_| feed_bus == bus) else {
                        continue;
                    };
                    if let Some(slot) = self.r.slot_at(&bus, Some(format)) {
                        let frame = Nv12Image::solid(
                            format.width,
                            format.height,
                            16,
                            128,
                            128,
                            CanvasColor::default().output_tag(),
                        )
                        .unwrap();
                        slot.latest
                            .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                                tick: t,
                                generation: 1,
                                frame: Arc::new(frame),
                            })));
                    }
                }
            }
        }
        // The bake consumer publishes the pre-bake canvas before the router.
        let clean = canvas();
        self.r.publish_clean(t, &clean);
        self.clean.push((t, clean));
        // The baked Program picture, for a reformatted output's key (#342 B3).
        self.r.publish_program(t, &canvas());
        // #501: the router's own cost, never the host's preemption (see
        // [`ThreadTimes::tight`] and [`RouterCost::of`]).
        let (wa, before) = ThreadTimes::tight();
        let w1 = Instant::now();
        self.r
            .on_tick(t, pts(t), &mut self.d, &mut self.rec)
            .unwrap();
        self.max_router = self.max_router.max(w1.elapsed());
        let (after, wd, retakes) = ThreadTimes::tight_after();
        self.router_cost
            .add(RouterCost::of(before, after, wa, wd), retakes);
        // A live worker encodes within the tick period.
        std::thread::sleep(std::time::Duration::from_millis(2));
        settle_workers(&self.r, self.settle);
    }
    fn windows_of(&self, o: usize) -> Vec<&Vec<(i64, bool)>> {
        self.rec
            .windows
            .iter()
            .filter(|w| w.0 == o)
            .map(|w| &w.1)
            .collect()
    }
    fn results(&self) -> Vec<TakeResult> {
        self.outcomes.try_iter().map(|o| o.outcome).collect()
    }
    /// Simulate a consumer gap on Clean exactly as the pipeline computes it:
    /// `substitute_clean(skip_from..t)` is called for the missing range
    /// (never published/ticked at all — the hot queue shed them), BEFORE
    /// this tick's own `publish_clean`/`on_tick` for the surviving tick `t`,
    /// matching the pipeline's call order.
    fn tick_after_clean_gap(&mut self, skip_from: u64, t: u64) {
        self.r.substitute_clean(skip_from..t);
        self.tick(t);
    }
}

fn src() -> PictureBus {
    PictureBus::Source("cam".to_owned())
}

/// Cast HEVC followers (design F3): a take on a parent moves its follower
/// to the same bus at the follower's own settings (one shared key for two
/// followers on one bus), both cut together when both are warm, a follower
/// is offered windows only while its picture is its parent's, and it is
/// never addressable from outside.
#[test]
fn a_follower_tracks_its_parents_bus_at_its_own_settings() {
    // Outputs 0 and 1 are configured; 2 follows 0, 3 follows 1.
    let mut x = harness_following(4, 6, &[(2, 0), (3, 1)]);
    for t in 0..5 {
        x.tick(t);
    }
    assert!(
        x.d.follower_aligned(2) && x.d.follower_aligned(3),
        "both on Program"
    );
    // An outside take on a follower is refused.
    x.h.try_take(take("outside", 2, src())).unwrap();
    x.tick(5);
    assert!(x.outcomes.try_iter().any(|o| o.operation_id == "outside"
        && o.outcome == TakeResult::Refused(RefuseReason::Unroutable)));
    // Both parents to the same source.
    x.h.try_take(take("a", 0, src())).unwrap();
    x.h.try_take(take("b", 1, src())).unwrap();
    let mut applied = Vec::new();
    let mut t = 6;
    while t < 6 + OPEN_DEADLINE_TICKS {
        x.tick(t);
        t += 1;
        applied.extend(
            x.outcomes
                .try_iter()
                .inspect(|o| {
                    assert!(
                        !o.operation_id.starts_with("follower:"),
                        "internal outcome leaked"
                    );
                })
                .filter(|o| o.outcome == TakeResult::Applied)
                .map(|o| o.operation_id),
        );
        if applied.len() == 2 && x.d.binding_video_key(2) != Some(1) {
            break;
        }
    }
    assert_eq!(applied.len(), 2, "both parent takes applied: {applied:?}");
    assert!(
        x.d.follower_aligned(2) && x.d.follower_aligned(3),
        "followers on the source"
    );
    let parent_key = x.d.binding_video_key(0);
    let follower_key = x.d.binding_video_key(2);
    assert_eq!(
        x.d.binding_video_key(1),
        parent_key,
        "parents share one key"
    );
    assert_eq!(
        x.d.binding_video_key(3),
        follower_key,
        "followers share one key"
    );
    assert_ne!(
        parent_key, follower_key,
        "the follower encodes at its own settings"
    );
    assert_eq!(
        x.h.snapshot().dynamic_encoders_live,
        2,
        "one encoder per (bus, settings)"
    );
    // Back to Program on parent 0: its follower follows; 1/3 untouched.
    x.h.try_take(take("c", 0, PictureBus::Program)).unwrap();
    let start = t;
    let mut back = false;
    for t in start..start + 40 {
        x.tick(t);
        if x.d.binding_video_key(0) == Some(0) && x.d.binding_video_key(2) == Some(1) {
            back = true;
            break;
        }
    }
    assert!(
        back,
        "the follower returned to its Program rendition with its parent"
    );
    assert!(x.d.follower_aligned(2));
    assert!(x.d.follower_aligned(3), "the other pair is untouched");
    assert_eq!(x.d.binding_video_key(3), follower_key);
}

/// Chaos (design F4): the follower cannot get an encoder (its opens fail):
/// the parent's take applies untouched, the follower is withheld (never a
/// window of another picture), its outcomes stay internal, it retries only
/// every `ALIGN_RETRY_TICKS`, and it aligns once an encoder is available.
#[test]
fn a_follower_without_an_encoder_never_touches_its_parent() {
    let refuse_follower = Arc::new(AtomicBool::new(true));
    let refusing = Arc::clone(&refuse_follower);
    let opens = Arc::new(AtomicUsize::new(0));
    let counting = Arc::clone(&opens);
    let enc = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |settings| {
        if settings == 1 {
            counting.fetch_add(1, Ordering::Relaxed);
            if refusing.load(Ordering::Relaxed) {
                return Err(OpenError::Failed("no encoder".to_owned()));
            }
        }
        let e: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&enc),
        });
        Ok(e)
    });
    let mut x = harness_inner(2, 6, Some(open), false, None, Vec::new(), None, &[(1, 0)]);
    x.d = dispatcher_following(2, &[(1, 0)]);
    for t in 0..5 {
        x.tick(t);
    }
    let follower_windows_before = x.windows_of(1).len();
    x.h.try_take(take("a", 0, src())).unwrap();
    let mut applied = false;
    let mut t = 5;
    let end = 5 + ALIGN_RETRY_TICKS - 10;
    while t < end {
        x.tick(t);
        t += 1;
        applied |= x
            .outcomes
            .try_iter()
            .inspect(|o| assert!(!o.operation_id.starts_with("follower:")))
            .any(|o| o.operation_id == "a" && o.outcome == TakeResult::Applied);
    }
    assert!(applied, "the parent's take applied without its follower");
    assert!(!x.d.follower_aligned(1), "the follower is unaligned");
    assert_eq!(
        opens.load(Ordering::Relaxed),
        1,
        "one attempt per retry period"
    );
    let withheld_from = x.windows_of(1).len();
    // Withheld: no follower window while unaligned (only the ones before
    // the parent's cut, on Program).
    for _ in 0..5 {
        x.tick(t);
        t += 1;
    }
    assert_eq!(
        x.windows_of(1).len(),
        withheld_from,
        "no window of another picture"
    );
    assert!(withheld_from >= follower_windows_before);
    // An encoder becomes available: the next retry aligns it.
    refuse_follower.store(false, Ordering::Relaxed);
    let deadline = t + ALIGN_RETRY_TICKS + OPEN_DEADLINE_TICKS;
    while t < deadline && !x.d.follower_aligned(1) {
        x.tick(t);
        t += 1;
    }
    assert!(x.d.follower_aligned(1), "aligned after the retry");
    assert_eq!(opens.load(Ordering::Relaxed), 2);
    x.tick(t);
    x.tick(t + 1);
    assert!(
        x.windows_of(1).len() > withheld_from,
        "offered again once aligned"
    );
}

/// Soak (design F4): 200 takes on a parent, alternating three buses at
/// irregular intervals (some superseding a take still in flight). Every
/// window the follower is offered carries its parent's picture (it is
/// offered only on a tick where its key's content equals the parent's),
/// encoders never exceed one per (bus, settings), Program never misses a
/// window, and the follower ends aligned with its parent.
#[test]
fn two_hundred_parent_takes_never_offer_a_follower_window_of_another_picture() {
    let mut x = harness_following(2, 6, &[(1, 0)]);
    for t in 0..5 {
        x.tick(t);
    }
    let buses = [
        src(),
        PictureBus::Source("cam2".to_owned()),
        PictureBus::Program,
    ];
    let mut t = 5;
    let mut offered_while_unaligned = 0;
    let mut offered = 0;
    for n in 0..200_u64 {
        let bus = buses[usize::try_from(n % 3).unwrap()].clone();
        x.h.try_take(take(&format!("t{n}"), 0, bus)).unwrap();
        // 1..=12 ticks: often shorter than an open, so takes supersede.
        for _ in 0..=((n * 7) % 12) {
            let before = x.windows_of(1).len();
            x.tick(t);
            t += 1;
            if x.windows_of(1).len() > before {
                offered += 1;
                if !x.d.follower_aligned(1) {
                    offered_while_unaligned += 1;
                }
            }
            let keys = x.r.dynamic_keys();
            let mut seen = std::collections::HashSet::new();
            for (bus, format, settings, _) in &keys {
                assert!(
                    seen.insert((bus.clone(), *format, *settings)),
                    "two encoders for one (bus, settings) at {t}: {keys:?}"
                );
            }
            assert!(
                x.h.snapshot().dynamic_encoders_live <= 6,
                "within the budget"
            );
            let _ = x.results();
        }
    }
    assert_eq!(
        offered_while_unaligned, 0,
        "a follower window of another picture"
    );
    assert!(offered > 0, "the follower carried windows during the churn");
    // Settle on the last bus: the follower aligns with its parent.
    let end = t + OPEN_DEADLINE_TICKS + ALIGN_RETRY_TICKS;
    while t < end && !(x.d.follower_aligned(1) && x.r.outputs[1].bus == x.r.outputs[0].bus) {
        x.tick(t);
        t += 1;
    }
    assert!(x.d.follower_aligned(1), "the follower ends aligned");
    assert_eq!(x.r.outputs[1].bus, x.r.outputs[0].bus);
    // Window w closes at tick w + 1: ticks 0..t closed windows 0..t-1.
    assert_eq!(
        x.windows_of(0).len(),
        usize::try_from(t - 1).unwrap(),
        "the parent never missed a window"
    );
}

/// Chaos (design F4): the follower's open hangs. The parent's take applies
/// on its own schedule, every consumer tick stays bounded, the follower is
/// withheld (no window), its open is released at its deadline, and the
/// follower's outcome never reaches a caller.
#[test]
fn a_hung_follower_open_never_delays_its_parent() {
    let (_hold, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let enc = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |settings| {
        if settings == 1 {
            let _ = wait.lock().unwrap().recv(); // the follower's open hangs
            return Err(OpenError::Failed("unreachable".to_owned()));
        }
        let e: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&enc),
        });
        Ok(e)
    });
    let mut x = harness_inner(2, 6, Some(open), false, None, Vec::new(), None, &[(1, 0)]);
    x.d = dispatcher_following(2, &[(1, 0)]);
    for t in 0..5 {
        x.tick(t);
    }
    // The parent's open is queued behind nothing (the follower's is issued
    // after it in the same drain), so it applies normally.
    x.h.try_take(take("a", 0, src())).unwrap();
    let mut applied = None;
    let mut t = 5;
    let follower_before = x.windows_of(1).len();
    while t < 5 + OPEN_DEADLINE_TICKS + 5 {
        let started = Instant::now();
        x.tick(t);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "consumer never waits"
        );
        for o in x.outcomes.try_iter() {
            assert!(!o.operation_id.starts_with("follower:"));
            if o.operation_id == "a" && o.outcome == TakeResult::Applied {
                applied = Some(t);
            }
        }
        t += 1;
    }
    let applied = applied.expect("the parent applied while its follower's open hangs");
    assert!(
        applied < 5 + OPEN_DEADLINE_TICKS,
        "not delayed by the follower"
    );
    assert!(!x.d.follower_aligned(1));
    assert!(
        x.windows_of(1).len() <= follower_before + usize::try_from(applied - 5).unwrap(),
        "no follower window after the parent's cut"
    );
    // Window w closes at tick w + 1: ticks 0..t closed windows 0..t-1.
    assert_eq!(
        x.windows_of(0).len(),
        usize::try_from(t - 1).unwrap(),
        "Program continuous"
    );
}

/// Chaos (design F4): the follower's live encoder dies after it aligned.
/// Its key fails alone: the follower falls back to its Program rendition,
/// is withheld (its parent is on a source), the parent keeps its source,
/// and the follower re-aligns on a later retry with a healthy encoder.
#[test]
fn a_dying_follower_encoder_is_withheld_and_never_touches_its_parent() {
    let die = Arc::new(AtomicBool::new(false));
    let dying = Arc::clone(&die);
    let enc = Arc::new(AtomicUsize::new(0));
    let opens = Arc::new(AtomicUsize::new(0));
    let counting = Arc::clone(&opens);
    let open: OpenFn = Box::new(move |settings| {
        let first_follower = settings == 1 && counting.fetch_add(1, Ordering::SeqCst) == 0;
        let e: Box<dyn LiveEncoder> = if first_follower {
            Box::new(Dying {
                inner: FakeEnc {
                    forced: false,
                    encoded: Arc::clone(&enc),
                },
                die: Arc::clone(&dying),
                block: None,
            })
        } else {
            Box::new(FakeEnc {
                forced: false,
                encoded: Arc::clone(&enc),
            })
        };
        Ok(e)
    });
    let mut x = harness_inner(2, 6, Some(open), false, None, Vec::new(), None, &[(1, 0)]);
    x.d = dispatcher_following(2, &[(1, 0)]);
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("a", 0, src())).unwrap();
    let mut t = 5;
    while t < 5 + OPEN_DEADLINE_TICKS && !(x.d.follower_aligned(1) && x.r.outputs[1].bus == src()) {
        x.tick(t);
        t += 1;
    }
    assert!(x.d.follower_aligned(1), "aligned on the source");
    let parent_key = x.d.binding_video_key(0);
    die.store(true, Ordering::SeqCst);
    let mut withheld = false;
    for _ in 0..WEDGED_ENCODER_TICKS + 20 {
        x.tick(t);
        t += 1;
        if !x.d.follower_aligned(1) {
            withheld = true;
            break;
        }
    }
    assert!(withheld, "a dead follower key is withheld");
    assert_eq!(
        x.d.binding_video_key(0),
        parent_key,
        "the parent keeps its source"
    );
    assert_eq!(x.r.outputs[0].bus, src());
    assert!(!x
        .outcomes
        .try_iter()
        .any(|o| o.operation_id.starts_with("follower:")
            || matches!(o.outcome, TakeResult::Fallback(_)) && o.output_index == 0));
    // A later retry opens a healthy encoder and re-aligns.
    let end = t + ALIGN_RETRY_TICKS + OPEN_DEADLINE_TICKS;
    while t < end && !x.d.follower_aligned(1) {
        x.tick(t);
        t += 1;
    }
    assert!(x.d.follower_aligned(1), "re-aligned after the retry");
    assert!(opens.load(Ordering::SeqCst) >= 2);
    // Window w closes at tick w + 1: ticks 0..t closed windows 0..t-1.
    assert_eq!(
        x.windows_of(0).len(),
        usize::try_from(t - 1).unwrap(),
        "Program continuous"
    );
}

#[test]
fn a_take_opens_one_encoder_moves_at_a_rap_and_lingers_out() {
    let mut x = harness(2, 6, None);
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("a", 1, src())).unwrap();
    let mut applied_at = None;
    let mut now = 5;
    while now < 5 + OPEN_DEADLINE_TICKS && applied_at.is_none() {
        x.tick(now);
        applied_at = x
            .outcomes
            .try_iter()
            .find(|o| o.outcome == TakeResult::Applied)
            .map(|o| {
                // The control plane persists from the outcome alone (D1).
                assert_eq!(o.bus, src(), "applied carries the taken bus");
                o.tick
            });
        now += 1;
    }
    let at = applied_at.expect("applied within the open deadline");
    assert_eq!(x.d.video_key_count(), 2, "+1 encoder");
    assert_eq!(x.d.binding_video_key(1), Some(1));
    assert_eq!(
        x.d.binding_video_key(0),
        Some(0),
        "the other output stays on Program"
    );
    let o1 = x.windows_of(1);
    let first_moved = o1
        .iter()
        .find(|w| w.first().is_some_and(|p| p.0 == i64::try_from(at).unwrap()))
        .unwrap();
    assert!(
        first_moved[0].1,
        "the moved output's first packet is a self-contained RAP"
    );
    let ptss: Vec<i64> = o1.iter().filter_map(|w| w.first().map(|p| p.0)).collect();
    assert!(
        ptss.windows(2).all(|w| w[1] == w[0] + 1),
        "PTS step constant: {ptss:?}"
    );
    let o0: Vec<i64> = x
        .windows_of(0)
        .iter()
        .filter_map(|w| w.first().map(|p| p.0))
        .collect();
    assert!(o0.windows(2).all(|w| w[1] == w[0] + 1) && o0.len() >= usize::try_from(at).unwrap());
    // Back to Program: +0 encoders.
    x.h.try_take(take("b", 1, PictureBus::Program)).unwrap();
    let mut back = None;
    for t in now..now + 40 {
        x.tick(t);
        if x.outcomes
            .try_iter()
            .any(|o| o.operation_id == "b" && o.outcome == TakeResult::Applied)
        {
            back = Some(t);
            break;
        }
    }
    let back = back.expect("back on Program");
    assert_eq!(x.d.binding_video_key(1), Some(0));
    assert_eq!(x.d.video_key_count(), 2, "+0 encoders back to Program");
    assert_eq!(x.h.snapshot().dynamic_encoders_live, 1, "lingering");
    for t in back + 1..=back + LINGER_TICKS + 1 {
        x.tick(t);
    }
    assert_eq!(
        x.h.snapshot().dynamic_encoders_live,
        0,
        "closed after the linger"
    );
    assert!(x.d.is_key_failed(1), "retired");
    let before = x.encoded.load(Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(
        x.encoded.load(Ordering::Relaxed),
        before,
        "reaped worker encodes nothing more"
    );
}

#[test]
fn a_wedged_open_never_delays_program_and_is_refused_at_its_deadline() {
    let (_hold, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let open: OpenFn = Box::new(move |_| {
        let _ = wait.lock().unwrap().recv(); // never returns while the test runs
        Err(OpenError::Failed("unreachable".to_owned()))
    });
    let mut x = harness(2, 6, Some(open));
    x.tick(0);
    x.h.try_take(take("a", 1, src())).unwrap();
    for t in 1..=OPEN_DEADLINE_TICKS + 3 {
        let started = Instant::now();
        x.tick(t);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "consumer never waits"
        );
        // Every output's window t-? closes on time: one window per output per tick.
        assert_eq!(
            x.windows_of(0).len(),
            usize::try_from(t).unwrap(),
            "late/missing window at {t}"
        );
        assert_eq!(x.windows_of(1).len(), usize::try_from(t).unwrap());
    }
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::EncoderNotReady)]
    );
    assert_eq!(
        x.d.binding_video_key(1),
        Some(0),
        "the output keeps its feed"
    );
    assert_eq!(x.h.snapshot().opens_in_flight, 0, "reservation released");
}

#[test]
fn two_takes_against_the_last_free_slot_admit_one() {
    // The old last-slot count is gone (ADR-0122). A full open queue
    // refuses both takes and opens nothing.
    let mut x = harness(3, 1, None);
    x.r.fill_open_queue_for_test();
    x.tick(0);
    x.h.try_take(take("a", 1, src())).unwrap();
    x.tick(1);
    let mut y = take("b", 2, PictureBus::Source("cam2".to_owned()));
    y.principal = "q".to_owned();
    x.h.try_take(y).unwrap();
    let mut got = Vec::new();
    for t in 2..40 {
        x.tick(t);
        got.extend(x.outcomes.try_iter().map(|o| (o.operation_id, o.outcome)));
    }
    let refused = TakeResult::Refused(RefuseReason::Capacity);
    assert!(got.contains(&("a".to_owned(), refused)), "{got:?}");
    assert!(got.contains(&("b".to_owned(), refused)), "{got:?}");
    assert_eq!(x.d.video_key_count(), 1, "a full queue opened nothing");
}

#[test]
fn a_wedged_aux_degrades_then_falls_back_and_a_dead_aux_falls_back_at_once() {
    let mut x = harness(2, 6, None);
    x.tick(0);
    x.h.try_take(take("a", 1, src())).unwrap();
    let mut t = 1;
    while !x
        .outcomes
        .try_iter()
        .any(|o| o.outcome == TakeResult::Applied)
    {
        x.tick(t);
        t += 1;
        assert!(t < 60);
    }
    x.aux_publishes = false;
    let wedged_at = t;
    let mut degraded_at = None;
    let mut fell_back_at = None;
    for _ in 0..FALLBACK_AFTER_TICKS + 20 {
        x.tick(t);
        if degraded_at.is_none() && x.h.snapshot().outputs[1].degraded {
            degraded_at = Some(t);
        }
        if x.outcomes
            .try_iter()
            .any(|o| o.outcome == TakeResult::Fallback(FallbackReason::AuxFailed))
        {
            fell_back_at = Some(t);
            break;
        }
        t += 1;
    }
    let held = |at: Option<u64>| at.map(|a| a - wedged_at + 1);
    assert_eq!(
        held(degraded_at),
        Some(DEGRADED_AFTER_TICKS),
        "degraded at 60 held ticks"
    );
    assert_eq!(
        held(fell_back_at),
        Some(FALLBACK_AFTER_TICKS),
        "fallback at 150"
    );
    for _ in 0..10 {
        t += 1;
        x.tick(t);
    }
    assert_eq!(x.d.binding_video_key(1), Some(0), "back on Program");
    assert_eq!(
        x.windows_of(0).len(),
        usize::try_from(t).unwrap(),
        "Program unaffected"
    );
    // Dead aux: a fresh take refused FeedNotFresh, an applied one falls back at once.
    x.aux_publishes = true;
    x.h.try_take(take("c", 1, src())).unwrap();
    while !x
        .outcomes
        .try_iter()
        .any(|o| o.outcome == TakeResult::Applied)
    {
        t += 1;
        x.tick(t);
    }
    x.failed.store(true, Ordering::Release);
    t += 1;
    x.tick(t);
    assert_eq!(
        x.results(),
        vec![TakeResult::Fallback(FallbackReason::AuxFailed)]
    );
    x.h.try_take(take("d", 1, src())).unwrap();
    for _ in 0..=TAKE_PRIME_DEADLINE_TICKS {
        t += 1;
        x.tick(t);
    }
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::FeedNotFresh)]
    );
}

/// Test 2 (slow open): the encoder opens after 2 s, far past the 90-tick
/// deadline of this harness. Bounds: every Program window closes on its tick
/// (one window per output per tick), no tick of the consumer waits > 200 ms,
/// the take is refused at exactly its deadline, the late encoder is reaped
/// (never registered: still 1 key) and the output keeps its feed.
#[test]
fn a_slow_open_never_delays_program_and_its_late_encoder_is_reaped() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let enc = Arc::clone(&encoded);
    let open: OpenFn = Box::new(move |_| {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let e: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&enc),
        });
        Ok(e)
    });
    let mut x = harness(2, 6, Some(open));
    x.tick(0);
    x.h.try_take(take("a", 1, src())).unwrap();
    let mut refused_at = None;
    let mut t = 1;
    while t <= OPEN_DEADLINE_TICKS + 3 {
        let started = Instant::now();
        x.tick(t);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "consumer never waits"
        );
        assert_eq!(
            x.windows_of(0).len(),
            usize::try_from(t).unwrap(),
            "window at {t}"
        );
        assert_eq!(x.windows_of(1).len(), usize::try_from(t).unwrap());
        if let Some(o) = x.outcomes.try_iter().next() {
            assert_eq!(
                o.outcome,
                TakeResult::Refused(RefuseReason::EncoderNotReady)
            );
            refused_at = Some(o.tick);
        }
        t += 1;
    }
    // Admitted at tick 2 (tick 1 primes: the slot gets its first frame).
    let refused_at = refused_at.expect("refused at the deadline");
    assert!(
        (OPEN_DEADLINE_TICKS..=OPEN_DEADLINE_TICKS + 2).contains(&refused_at),
        "refused at the deadline, got {refused_at}"
    );
    // Let the open finish; its encoder arrives late and goes to the reaper.
    let open_started = Instant::now();
    while open_started.elapsed() < std::time::Duration::from_millis(2300) {
        x.tick(t);
        t += 1;
    }
    assert_eq!(
        x.d.video_key_count(),
        1,
        "the late encoder is never registered"
    );
    assert_eq!(
        x.d.binding_video_key(1),
        Some(0),
        "the output keeps its feed"
    );
    assert_eq!(x.h.snapshot().opens_in_flight, 0);
    assert_eq!(
        encoded.load(Ordering::Relaxed),
        0,
        "the late encoder never encodes"
    );
    assert_eq!(x.windows_of(0).len(), usize::try_from(t - 1).unwrap());
}

/// Test 5 (flapping source): the source is live for 60 ticks, dark for 60,
/// four times. A take issued in a dark phase (5 ticks after going dark, past
/// the 500 ms hold) is refused `FeedNotFresh` and never applied, even when the
/// encoder for that bus already lingers (+0 path); takes in live phases apply.
#[test]
fn a_flapping_source_never_gets_a_take_while_not_fresh() {
    let mut x = harness(2, 6, None);
    let mut results: Vec<(String, TakeResult)> = Vec::new();
    for t in 0..240_u64 {
        let phase = t / 60;
        let at = t % 60;
        x.live = phase % 2 == 0;
        if at == 5 {
            x.h.try_take(take(&format!("src{phase}"), 1, src()))
                .unwrap();
        }
        if x.live && at == 45 {
            x.h.try_take(take(&format!("pgm{phase}"), 1, PictureBus::Program))
                .unwrap();
        }
        x.tick(t);
        for o in x.outcomes.try_iter() {
            if !x.live && o.outcome == TakeResult::Applied {
                assert_ne!(
                    x.d.binding_video_key(1),
                    Some(1),
                    "applied while dark at {t}"
                );
            }
            results.push((o.operation_id, o.outcome));
        }
        if !x.live && at > 3 {
            assert_eq!(
                x.d.binding_video_key(1),
                Some(0),
                "dark phase stays on Program at {t}"
            );
        }
    }
    let of = |id: &str| -> Vec<TakeResult> {
        results
            .iter()
            .filter(|(op, _)| op == id)
            .map(|(_, r)| *r)
            .collect()
    };
    for live in ["src0", "src2", "pgm0", "pgm2"] {
        assert_eq!(of(live), vec![TakeResult::Applied], "{live}: {results:?}");
    }
    for dark in ["src1", "src3"] {
        assert_eq!(
            of(dark),
            vec![TakeResult::Refused(RefuseReason::FeedNotFresh)],
            "{dark}: {results:?}"
        );
    }
    assert_eq!(
        x.d.video_key_count(),
        2,
        "one encoder for the bus, re-used (+0)"
    );
}

/// A source whose open blocks until `open`; counts its video starts and stops.
#[derive(Default)]
struct SlowRail {
    open: AtomicBool,
    starts: AtomicUsize,
    stops: AtomicUsize,
}

impl multiview_engine::RailDriver<Nv12Image> for SlowRail {
    fn store(&self, _: &str) -> Option<Arc<TileStore<Nv12Image>>> {
        None
    }
    fn transition(
        &self,
        _: &str,
        from: multiview_engine::Rails,
        to: multiview_engine::Rails,
        _: Option<multiview_engine::RequestedSize>,
    ) -> Result<multiview_engine::Rails, multiview_engine::RailFailure> {
        if to.video && !from.video {
            self.starts.fetch_add(1, Ordering::SeqCst);
            let end = Instant::now() + std::time::Duration::from_secs(10);
            while !self.open.load(Ordering::SeqCst) && Instant::now() < end {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        } else if from.video && !to.video {
            self.stops.fetch_add(1, Ordering::SeqCst);
        }
        Ok(to)
    }
    fn resolve(&self, _: &str, asked: multiview_engine::Rails) -> multiview_engine::Rails {
        asked
    }
    fn progress(&self, _: &str, _: multiview_engine::Rails) -> u64 {
        0
    }
}

/// #745: a refused take releases the routed feed and its demand on the source,
/// but the source keeps opening for its close-after time. So a source that
/// needs 120 ticks (4 s at 29.97 fps) for its first picture, more than two
/// prime deadlines, starts once and a re-issued take of it applies.
#[test]
fn a_slow_source_keeps_opening_across_refused_takes() {
    let rail = Arc::new(SlowRail::default());
    let driver: Arc<dyn multiview_engine::RailDriver<Nv12Image>> = Arc::<SlowRail>::clone(&rail);
    let manager = multiview_engine::DemandManager::new(
        multiview_engine::SourceRegistry::new(),
        driver,
        multiview_engine::DemandConfig::default(),
    );
    manager.start();
    let wanted = |want: bool| {
        let end = Instant::now() + std::time::Duration::from_secs(10);
        while manager.status("cam").wanted.video != want {
            assert!(Instant::now() < end, "demand never became {want}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    let mut x = harness(2, 6, None);
    x.r.attach_route_demand(&manager);
    x.live = false;
    x.h.try_take(take("cast:0", 1, src())).unwrap();
    let mut refused = 0;
    let mut applied = None;
    let mut taken = true;
    for t in 0..400_u64 {
        // The open returns between the first and the second take's refusal,
        // the first picture comes later still.
        if t == 70 {
            rail.open.store(true, Ordering::SeqCst);
        }
        x.live = t >= 120;
        x.tick(t);
        if std::mem::take(&mut taken) {
            wanted(true);
        }
        for o in x.outcomes.try_iter().collect::<Vec<_>>() {
            if o.outcome == TakeResult::Applied {
                applied = Some(t);
            } else {
                assert_eq!(o.outcome, TakeResult::Refused(RefuseReason::FeedNotFresh));
                refused += 1;
                assert!(x.r.slot(&src()).is_none(), "the feed is released");
                wanted(false);
                x.h.try_take(take(&format!("cast:{refused}"), 1, src()))
                    .unwrap();
                taken = true;
            }
        }
        if applied.is_some() {
            break;
        }
    }
    assert_eq!(refused, 2, "two takes ended before the first picture");
    assert!(applied.is_some_and(|t| t >= 120), "applied at {applied:?}");
    assert_eq!(rail.starts.load(Ordering::SeqCst), 1, "opened once");
    assert_eq!(rail.stops.load(Ordering::SeqCst), 0, "never closed");
    manager.shutdown();
}

/// A live encoder whose `finish()` blocks until the test releases it (test
/// 6). `entered` / `exited` record where the close is, so the test proves
/// causally that the router kept ticking while `finish()` was still running
/// (#501): a router that waited on the close could not tick until `finish()`
/// returned, and `finish()` returns only when the test releases it or, as a
/// hang guard, after [`SLOW_FINISH_GUARD`].
struct SlowFinish {
    inner: FakeEnc,
    entered: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

/// How long a [`SlowFinish`] close waits for its release before it returns
/// anyway, so a regression fails the test instead of hanging it.
const SLOW_FINISH_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

impl VideoEncodeWorker for SlowFinish {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        self.inner.encode(item)
    }
    fn reorder_bound(&self) -> ReorderBound {
        ReorderBound::NoReorder
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        self.entered.store(true, Ordering::SeqCst);
        let _ = self
            .release
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recv_timeout(SLOW_FINISH_GUARD);
        self.exited.store(true, Ordering::SeqCst);
        Ok(Vec::new())
    }
    fn force_keyframe(&mut self) {
        self.inner.force_keyframe();
    }
}

impl LiveEncoder for SlowFinish {
    fn start_at(&mut self, t0: u64) {
        self.inner.start_at(t0);
    }
    fn time_base(&self) -> Rational {
        self.inner.time_base()
    }
    fn move_gate(&self) -> MoveGate {
        self.inner.move_gate()
    }
}

/// One gated [`SlowFinish`] close: where it is, and its release.
struct HeldClose {
    entered: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    release: std::sync::mpsc::Sender<()>,
}

/// Opens [`SlowFinish`] encoders, recording each one's [`HeldClose`].
fn slow_finish_opener(held: &Arc<std::sync::Mutex<Vec<HeldClose>>>) -> OpenFn {
    let encoded = Arc::new(AtomicUsize::new(0));
    let opened = Arc::clone(held);
    Box::new(move |_| {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let entered = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        opened.lock().unwrap().push(HeldClose {
            entered: Arc::clone(&entered),
            exited: Arc::clone(&exited),
            release,
        });
        let e: Box<dyn LiveEncoder> = Box::new(SlowFinish {
            inner: FakeEnc {
                forced: false,
                encoded: Arc::clone(&encoded),
            },
            entered,
            exited,
            release: std::sync::Mutex::new(gate),
        });
        Ok(e)
    })
}

/// Test 6: closing an encoder whose finish never returns on its own never
/// blocks the consumer (#501).
///
/// Causal part: each close lands on its linger tick, `finish()` is entered,
/// and the router then runs [`SLOW_FINISH_TICKS`] more ticks (Program cadence
/// intact) while `finish()` is provably still inside, held by the test. A
/// router that waits for the close to complete cannot pass this.
///
/// Bounded-wait part: a router that waits a bounded time on a close (a timed
/// join, a sleep, a spin) would still tick on, so for EVERY close the longest
/// router call from just before the close through its held window must stay
/// within the router's own cost bound ([`RouterCost::of`]): no
/// call costs 50 ms of work plus waits (the bound before #501) or runs 20 ms
/// on a CPU, and host preemption (the whole #501 flake) never counts.
/// Repeated over
/// [`SLOW_CLOSES`] closes, every one judged, so a wait on any one of them
/// (the first, or one conditional on reaper state) fails.
#[test]
fn a_slow_close_never_blocks_the_consumer() {
    /// Ticks the router must run while a close is held: 3 s at 5 fps, the
    /// span of the old 3 s `finish()`.
    const SLOW_FINISH_TICKS: u64 = 16;
    /// Slow closes, every one judged.
    const SLOW_CLOSES: usize = 5;
    // Preemption correction is required where CI runs this test, never
    // silently absent there.
    #[cfg(target_os = "linux")]
    assert!(
        ThreadTimes::sample().is_some(),
        "/proc/thread-self/schedstat unreadable: the router bound would measure the host"
    );
    let held: Arc<std::sync::Mutex<Vec<HeldClose>>> = Arc::default();
    let mut x = harness(2, 6, Some(slow_finish_opener(&held)));
    x.tick(0);
    let mut t = 1;
    let mut windows = Vec::new();
    for rep in 0..SLOW_CLOSES {
        x.h.try_take(take(&format!("a{rep}"), 1, src())).unwrap();
        let by = t + 60;
        while !x.results().contains(&TakeResult::Applied) {
            x.tick(t);
            t += 1;
            assert!(t < by, "applied ({rep})");
        }
        x.h.try_take(take(&format!("b{rep}"), 1, PictureBus::Program))
            .unwrap();
        let by = t + 60;
        while !x.results().contains(&TakeResult::Applied) {
            x.tick(t);
            t += 1;
            assert!(t < by, "back on Program ({rep})");
        }
        // Run to the linger close; measure from before the close.
        x.router_cost = RouterCost::default();
        let close_by = t + LINGER_TICKS + 2;
        while x.h.snapshot().dynamic_encoders_live > 0 {
            x.tick(t);
            t += 1;
            assert!(t <= close_by, "closed at its linger tick ({rep})");
        }
        let (entered, exited) = {
            let held = held.lock().unwrap();
            assert_eq!(held.len(), rep + 1, "one encoder per take");
            let h = &held[rep];
            (Arc::clone(&h.entered), Arc::clone(&h.exited))
        };
        // The closing worker reaches `finish()` on its own thread; keep
        // ticking until it does (a bound on the worker, not on the router).
        let reached = Instant::now() + SETTLE_BOUND;
        while !entered.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < reached,
                "the close reached finish() ({rep})"
            );
            x.tick(t);
            t += 1;
        }
        // The router ticks on while the close is held inside `finish()`.
        for _ in 0..SLOW_FINISH_TICKS {
            x.tick(t);
            t += 1;
        }
        assert!(
            !exited.load(Ordering::SeqCst),
            "the router ran {SLOW_FINISH_TICKS} ticks only after finish() returned: it waited on the close ({rep})"
        );
        windows.push(x.router_cost);
        held.lock().unwrap()[rep].release.send(()).unwrap();
        let done = Instant::now() + SETTLE_BOUND;
        while !exited.load(Ordering::SeqCst) {
            assert!(Instant::now() < done, "the released close finishes ({rep})");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    // Measurement first: a window the harness's own reads made
    // inconclusive fails as that, never as a router verdict.
    assert!(
        windows.iter().all(|w| w.inconclusive == 0),
        "scheduler accounting inconclusive: a call is over a bound only by the harness's own stalled after-call reads: {windows:?}"
    );
    assert!(
        windows
            .iter()
            .all(|w| w.cost < ROUTER_COST_BOUND && w.on_cpu < ROUTER_CPU_BOUND),
        "a router call during a held close cost >= {ROUTER_COST_BOUND:?} or ran >= {ROUTER_CPU_BOUND:?} on a CPU: {windows:?}"
    );
    x.tick(t);
    t += 1;
    assert_eq!(
        x.windows_of(0).len(),
        usize::try_from(t - 1).unwrap(),
        "Program cadence"
    );
    assert_eq!(
        x.h.snapshot().reaper_overflow,
        0,
        "handed to the reaper, not dropped"
    );
    eprintln!("slow-close windows: {windows:?}");
}

/// A live encoder that counts its live worker threads (the encoder is owned
/// by the worker thread and dropped when that thread ends) and whose
/// `finish()` takes `finish_ms`.
struct Counted {
    inner: FakeEnc,
    live: Arc<AtomicUsize>,
    finish_ms: u64,
}

impl Counted {
    fn boxed(live: &Arc<AtomicUsize>, finish_ms: u64) -> Box<dyn VideoEncodeWorker> {
        live.fetch_add(1, Ordering::SeqCst);
        Box::new(Self {
            inner: FakeEnc {
                forced: false,
                encoded: Arc::new(AtomicUsize::new(0)),
            },
            live: Arc::clone(live),
            finish_ms,
        })
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl VideoEncodeWorker for Counted {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        self.inner.encode(item)
    }
    fn reorder_bound(&self) -> ReorderBound {
        ReorderBound::NoReorder
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        std::thread::sleep(std::time::Duration::from_millis(self.finish_ms));
        Ok(Vec::new())
    }
    fn force_keyframe(&mut self) {}
}

/// Register a live key in the dispatcher and the router, as `drain_opens`
/// does, around an arbitrary worker.
fn inject(
    r: &mut OutputRouter,
    d: &mut RenditionDispatcher,
    bus: PictureBus,
    worker: Box<dyn VideoEncodeWorker>,
) -> usize {
    let key = d
        .add_video_key(DtsTimeBase { num: 1, den: 5 }, Box::new(|_| true))
        .unwrap();
    let lost = Arc::new(AtomicBool::new(false));
    let generation = r.next_generation;
    r.next_generation += 1;
    let w = r
        .spawn_live_worker(
            key,
            generation,
            Rational::new(1, 5),
            worker,
            Arc::clone(&lost),
        )
        .unwrap();
    r.holdings_dirty = true;
    r.dynamic.push(DynamicKey {
        layout_start: None,
        formatted: FormattedTap::default(),
        bus,
        format: None,
        settings: 0,
        reset: None,
        reformat: false,
        pinned_for: None,
        key,
        worker: Some(w),
        force_at: force_cell(),
        principal: "p".to_owned(),
        linger_deadline: None,
        lingering_since: 0,
        last_fed: None,
        last_aux_tick: None,
        seen_event: false,
        lost,
        generation,
        silent: 0,
        starved: 0,
        refused_this_tick: false,
        reported_degraded: false,
    });
    key
}

/// A (lens 2 #1, lens 3 #1): 12 closes while the reaper is inside a 3 s
/// finish. The reaper queue (8) overflows; the overflowed handles are dropped
/// unjoined. Bound: every worker thread ends within 3 s + 1.5 s of the
/// closes (they finish concurrently because each input is closed before the
/// handoff), never serially behind the reaper (12 x 3 s), and no close call
/// takes > 50 ms.
#[test]
fn closes_beyond_the_reaper_queue_never_leave_a_worker_thread_running() {
    let live = Arc::new(AtomicUsize::new(0));
    let (mut r, _h, _aux) = router(
        1,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let mut d = dispatcher(1);
    let mut worst = std::time::Duration::ZERO;
    for i in 0..12 {
        let key = inject(
            &mut r,
            &mut d,
            PictureBus::Source(format!("s{i}")),
            Counted::boxed(&live, 3000),
        );
        let started = Instant::now();
        r.close(key, &mut d);
        worst = worst.max(started.elapsed());
    }
    assert!(r.reaper_overflow >= 3, "overflow: {}", r.reaper_overflow);
    assert!(
        worst < std::time::Duration::from_millis(50),
        "close {worst:?}"
    );
    let closed = Instant::now();
    while live.load(Ordering::SeqCst) > 0
        && closed.elapsed() < std::time::Duration::from_millis(4500)
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        live.load(Ordering::SeqCst),
        0,
        "every worker thread ended within {:?}",
        closed.elapsed()
    );
}

/// A: a live worker whose event queue is never drained never blocks. Bound:
/// 200 ticks encoded within 2 s with nobody reading (queue 64), every drop
/// counted, the key marked lost; the next consumer drain fails that key
/// alone (retired, output falls back) in < 50 ms; after close the thread ends.
#[test]
fn an_undrained_live_worker_drops_its_events_and_never_blocks() {
    let live = Arc::new(AtomicUsize::new(0));
    let (mut r, h, _aux) = router(
        1,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let mut d = dispatcher(1);
    let key = inject(&mut r, &mut d, src(), Counted::boxed(&live, 0));
    let started = Instant::now();
    let mut offered = 0_u64;
    while offered < 200 && started.elapsed() < std::time::Duration::from_secs(2) {
        let w = r.dynamic[0].worker.as_ref().unwrap();
        if w.offer(BakedTick {
            tick: offered,
            canvas: canvas(),
        })
        .is_ok()
        {
            offered += 1;
        } else {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    assert_eq!(offered, 200, "the worker kept taking input");
    let deadline = Instant::now();
    while r.dyn_dropped.load(Ordering::Relaxed) < 200 - 64
        && deadline.elapsed() < std::time::Duration::from_secs(1)
    {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(r.dyn_dropped.load(Ordering::Relaxed) >= 200 - 64);
    assert!(r.dynamic[0].lost.load(Ordering::Acquire));
    let tick = Instant::now();
    r.on_tick(1, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
        .unwrap();
    assert!(tick.elapsed() < std::time::Duration::from_millis(50));
    assert!(d.is_key_failed(key), "the key fails alone");
    assert_eq!(d.binding_video_key(0), Some(0), "Program untouched");
    assert!(h.snapshot().dropped_live_events >= 200 - 64);
    let closed = Instant::now();
    while live.load(Ordering::SeqCst) > 0 && closed.elapsed() < std::time::Duration::from_secs(1) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(live.load(Ordering::SeqCst), 0, "worker thread ended");
}

/// B (lens 2 #2): 200 sequential open/close cycles all succeed (the live cap
/// is the only bound, retired slots are reused), the stage vectors never grow
/// past base + live cap, and a closed worker's late event never reaches the
/// key that reused its slot.
#[test]
fn two_hundred_open_close_cycles_reuse_retired_slots() {
    let live = Arc::new(AtomicUsize::new(0));
    let (mut r, _h, _aux) = router(
        1,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let mut d = dispatcher(1);
    for i in 0..200 {
        let key = inject(&mut r, &mut d, src(), Counted::boxed(&live, 0));
        assert!(key >= 1, "cycle {i}");
        r.close(key, &mut d);
        r.drain_live_events(&mut d, &mut NoDelivery).unwrap();
    }
    assert!(
        d.video_key_count() <= 2,
        "slots reused: {}",
        d.video_key_count()
    );
    // A late event tagged with a closed worker's generation is dropped.
    // Let every closed worker end and its tail be drained (and counted).
    let waited = Instant::now();
    while live.load(Ordering::SeqCst) > 0 && waited.elapsed() < std::time::Duration::from_secs(2) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(live.load(Ordering::SeqCst), 0, "closed workers ended");
    r.drain_live_events(&mut d, &mut NoDelivery).unwrap();
    let key = inject(&mut r, &mut d, src(), Counted::boxed(&live, 0));
    let before = r.dyn_dropped.load(Ordering::Relaxed);
    r.dyn_tx
        .try_send((
            0,
            DispatchEvent::Video {
                key_index: key,
                tick: 0,
                timebase: Rational::new(1, 5),
                packets: vec![pkt(0, true)],
                watermark: None,
            },
        ))
        .unwrap();
    r.drain_live_events(&mut d, &mut NoDelivery).unwrap();
    assert_eq!(r.dyn_dropped.load(Ordering::Relaxed), before + 1);
    assert!(!d.is_key_failed(key), "the new key is untouched");
    assert!(!r.dynamic[0].seen_event);
}

/// P (final-head abuse HIGH): an event is accepted only when ONE live key has
/// both its generation and its key index. A closed worker's event tagged
/// (generation = reused slot, key index = reused slot) matches another live
/// key's generation but names the slot reused by a new key: it is dropped and
/// counted, the new key's stage is untouched and the key does not fail.
#[test]
fn an_event_whose_generation_and_key_disagree_is_dropped() {
    let live = Arc::new(AtomicUsize::new(0));
    let (mut r, _h, _aux) = router(
        1,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let mut d = dispatcher(1);
    let first = inject(&mut r, &mut d, src(), Counted::boxed(&live, 0));
    let other = inject(&mut r, &mut d, src(), Counted::boxed(&live, 0));
    assert_eq!((first, other), (1, 2));
    r.close(first, &mut d);
    // Let the closed worker end, then drain its tail (counted as dropped)
    // so the counter below measures only the injected event.
    let waited = Instant::now();
    while live.load(Ordering::SeqCst) > 1 && waited.elapsed() < std::time::Duration::from_secs(2) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(live.load(Ordering::SeqCst), 1, "the closed worker ended");
    r.drain_live_events(&mut d, &mut NoDelivery).unwrap();
    let reused_key = inject(&mut r, &mut d, src(), Counted::boxed(&live, 0));
    assert_eq!(reused_key, first, "the closed key's slot is reused");
    let reused = u64::try_from(reused_key).unwrap();
    assert!(
        r.dynamic
            .iter()
            .any(|k| k.generation == reused && k.key == other),
        "generation {reused} names the other live key"
    );
    let before = r.dyn_dropped.load(Ordering::Relaxed);
    // A timebase the key does not have: applied, it would fail the key.
    r.dyn_tx
        .try_send((
            reused,
            DispatchEvent::Video {
                key_index: reused_key,
                tick: 0,
                timebase: Rational::new(1, 7),
                packets: vec![pkt(0, true)],
                watermark: None,
            },
        ))
        .unwrap();
    r.drain_live_events(&mut d, &mut NoDelivery).unwrap();
    assert_eq!(r.dyn_dropped.load(Ordering::Relaxed), before + 1);
    assert!(!d.is_key_failed(reused_key), "the new key does not fail");
    assert!(
        !d.is_key_failed(other),
        "the generation's own key is untouched"
    );
    assert_eq!(
        d.counters().dropped_unbound,
        0,
        "nothing reached first stage"
    );
    assert!(r.dynamic.iter().all(|k| !k.seen_event));
}

/// B: an open whose result arrives on its deadline tick (before the take's
/// own deadline check) is reaped, never registered: no slot is consumed.
#[test]
fn a_deadline_missed_open_never_takes_a_slot() {
    let (release, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let encoded = Arc::new(AtomicUsize::new(0));
    let enc = Arc::clone(&encoded);
    let open: OpenFn = Box::new(move |_| {
        let _ = gate.lock().unwrap().recv();
        let e: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&enc),
        });
        Ok(e)
    });
    let mut x = harness(2, 6, Some(open));
    x.tick(0);
    x.h.try_take(take("a", 1, src())).unwrap();
    let mut t = 1;
    while x.r.opens.is_empty() {
        x.tick(t);
        t += 1;
        assert!(t < 10, "admitted");
    }
    let deadline = x.r.opens.values().next().unwrap().deadline;
    while t < deadline {
        x.tick(t);
        t += 1;
    }
    release.send(()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    x.tick(t);
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::EncoderNotReady)]
    );
    assert_eq!(x.d.video_key_count(), 1, "no slot consumed");
    assert_eq!(x.h.snapshot().dynamic_encoders_live, 0);
    assert_eq!(x.d.binding_video_key(1), Some(0));
}

/// D (lens 1 #1): the force is armed for tick T, the offer for T is dropped
/// and T+1 arrives (gap 1). The packet for T (a fill tick) is the keyframe,
/// not T+1, and a move with `at_tick = T` lands at T.
#[test]
fn a_forced_idr_lands_on_a_gap_filled_tick() {
    let force = force_cell();
    let mut w = GapFill {
        inner: Box::new(FakeEnc {
            forced: false,
            encoded: Arc::new(AtomicUsize::new(0)),
        }),
        force_at: Arc::clone(&force),
        next: None,
        last: None,
    };
    let t = 10;
    let mut packets = Vec::new();
    for tick in t - 3..t {
        packets.extend(
            w.encode(BakedTick {
                tick,
                canvas: canvas(),
            })
            .unwrap(),
        );
    }
    force.store(t, Ordering::Release);
    packets.extend(
        w.encode(BakedTick {
            tick: t + 1,
            canvas: canvas(),
        })
        .unwrap(),
    );
    let keys: Vec<(i64, bool)> = packets
        .iter()
        .map(|p| (p.pts().unwrap(), p.is_keyframe()))
        .collect();
    let t_i = i64::try_from(t).unwrap();
    assert!(keys.contains(&(t_i, true)), "T is the keyframe: {keys:?}");
    assert!(keys.contains(&(t_i + 1, false)), "only once: {keys:?}");
    // The dispatcher applies a move at T on that packet.
    let mut d = dispatcher(1);
    let key = d
        .add_video_key(
            DtsTimeBase { num: 1, den: 5 },
            Box::new(EncodedPacket::is_keyframe),
        )
        .unwrap();
    d.rebind_video(0, key, t, 1).unwrap();
    let mut rec = Rec::default();
    let now = Instant::now();
    let mark = |tick: i64| crate::rendition_workers::DtsWatermark {
        complete_before_ns: i128::from(tick + 1) * TICK_NS,
    };
    for p in packets {
        let tick = p.pts().unwrap();
        d.dispatch(
            DispatchEvent::Video {
                key_index: key,
                tick: u64::try_from(tick).unwrap(),
                timebase: Rational::new(1, 5),
                packets: vec![p],
                watermark: Some(mark(tick)),
            },
            now,
            &mut rec,
        )
        .unwrap();
    }
    for tick in 0..=t_i + 1 {
        d.dispatch(
            DispatchEvent::Video {
                key_index: 0,
                tick: u64::try_from(tick).unwrap(),
                timebase: Rational::new(1, 5),
                packets: vec![pkt(u64::try_from(tick).unwrap(), false)],
                watermark: Some(mark(tick)),
            },
            now,
            &mut rec,
        )
        .unwrap();
    }
    assert!(
        d.take_move_outcomes().contains(&MoveOutcome::Applied {
            output_index: 0,
            key,
            tick: t,
            parameter_sets_changed: false,
        }),
        "the rebind at T lands"
    );
}

/// C (lens 2 #3): over-long principal / operation ids are refused at the
/// mailbox; a take onto a key another principal's output subscribes does not
/// re-attribute that key (the holder keeps it, the newcomer is charged 0).
#[test]
fn untrusted_ids_are_bounded_and_a_held_key_is_never_re_attributed() {
    let mut x = harness(3, 6, None);
    let long = "x".repeat(MAX_TAKE_ID_BYTES + 1);
    let mut t1 = take("ok", 1, src());
    t1.principal.clone_from(&long);
    assert_eq!(x.h.try_take(t1), Err(TakeBusy));
    assert_eq!(x.h.try_take(take(&long, 1, src())), Err(TakeBusy));
    let mut fits = take(&"o".repeat(MAX_TAKE_ID_BYTES), 1, src());
    fits.principal = "p".repeat(MAX_TAKE_ID_BYTES);
    assert!(x.h.try_take(fits).is_ok(), "128 bytes fit");
    let mut t = 0;
    while !x.results().contains(&TakeResult::Applied) {
        x.tick(t);
        t += 1;
        assert!(t < 60, "applied");
    }
    let holder = "p".repeat(MAX_TAKE_ID_BYTES);
    assert_eq!(x.r.dynamic[0].principal, holder);
    // Past the per-key forced-IDR floor (the fake encoder has no natural IDR).
    for _ in 0..FORCE_FLOOR_TICKS {
        x.tick(t);
        t += 1;
    }
    let mut other = take("q-take", 2, src());
    other.principal = "q".to_owned();
    x.h.try_take(other).unwrap();
    let mut applied = false;
    for _ in 0..40 {
        x.tick(t);
        t += 1;
        if x.results().contains(&TakeResult::Applied) {
            applied = true;
            break;
        }
    }
    assert!(applied, "the newcomer rides the key");
    assert_eq!(x.d.video_key_count(), 2, "+0 encoders");
    assert_eq!(
        x.r.dynamic[0].principal, holder,
        "attribution stays with the holder"
    );
    assert!(
        x.r.has_capacity(),
        "a second caller is not refused while the open queue has room"
    );
}

/// PR #352 review (MEDIUM, media): an audio take on a `routable: false`
/// output is refused like a video take — `OutputKindUnroutable` at plan,
/// `Unroutable` at take — and nothing reaches the engine mailbox.
#[test]
fn the_control_adapter_refuses_audio_takes_on_an_unroutable_output() {
    use multiview_control::output_routing::{
        OutputRouting, OutputTakeRequest, PlanRefusal, RoutedAudio, TakeSubmitError,
    };
    let (mut r, h, _aux) = router(
        2,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let h = h.with_outputs(vec![
        RunOutput {
            id: Some("ok".into()),
            settings: 0,
            feed_format: None,
            base_format: None,
            routable: true,
            program_audio: true,
            audio_capability: multiview_config::OutputAudioCapability::new(
                multiview_config::TrackDelivery::None,
                multiview_config::TrackCapacity::AtMost(0),
            ),
            codec_name: String::new(),
        },
        RunOutput {
            id: Some("vaapi".into()),
            settings: 0,
            feed_format: None,
            base_format: None,
            routable: false,
            program_audio: true,
            audio_capability: multiview_config::OutputAudioCapability::new(
                multiview_config::TrackDelivery::None,
                multiview_config::TrackCapacity::AtMost(0),
            ),
            codec_name: String::new(),
        },
    ]);
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let outcomes = adapter.subscribe_outcomes().unwrap();
    let src = RoutedAudio::Source("bars".into());
    assert_eq!(
        adapter.plan_audio("vaapi", None, Some(&src)),
        Err(PlanRefusal::OutputKindUnroutable)
    );
    assert!(adapter.plan_audio("ok", None, Some(&src)).is_ok());
    let audio_take = |output: &str| OutputTakeRequest {
        operation_id: format!("op-{output}"),
        output: output.into(),
        video: None,
        audio: Some(src.clone()),
        layout: None,
        principal: "p".into(),
    };
    assert_eq!(
        adapter.try_take(audio_take("vaapi")),
        Err(TakeSubmitError::Unroutable)
    );
    adapter.try_take(audio_take("ok")).unwrap();
    let mut d = dispatcher(2);
    for t in 0..4 {
        r.on_tick(t, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
            .unwrap();
    }
    let seen: Vec<_> = std::iter::from_fn(|| {
        outcomes
            .recv_timeout(std::time::Duration::from_millis(200))
            .ok()
    })
    .map(|o| o.operation_id)
    .collect();
    assert!(
        seen.iter().all(|op| op != "op-vaapi"),
        "the refused take never reached the engine: {seen:?}"
    );
}

/// The control adapter maps config ids → router indices from the run's own
/// output map (binding ids), never from config order: with an internal anchor
/// at index 0 and outputs renamed/reordered, a take addressed to "renamed"
/// lands on index 1 and its outcome comes back named "renamed".
#[test]
fn the_control_adapter_maps_renamed_ids_to_their_own_index() {
    use multiview_control::output_routing::{OutputRouting, OutputTakeRequest, RoutedFeed};
    let (mut r, h, _aux) = router(
        3,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let h = h.with_outputs(vec![
        RunOutput {
            id: None,
            settings: 0,
            feed_format: None,
            base_format: None,
            routable: true,
            program_audio: true,
            audio_capability: multiview_config::OutputAudioCapability::new(
                multiview_config::TrackDelivery::None,
                multiview_config::TrackCapacity::AtMost(0),
            ),
            codec_name: String::new(),
        },
        RunOutput {
            id: Some("renamed".into()),
            settings: 0,
            feed_format: None,
            base_format: None,
            routable: true,
            program_audio: true,
            audio_capability: multiview_config::OutputAudioCapability::new(
                multiview_config::TrackDelivery::None,
                multiview_config::TrackCapacity::AtMost(0),
            ),
            codec_name: String::new(),
        },
        RunOutput {
            id: Some("zz-first".into()),
            settings: 0,
            feed_format: None,
            base_format: None,
            routable: false,
            program_audio: true,
            audio_capability: multiview_config::OutputAudioCapability::new(
                multiview_config::TrackDelivery::None,
                multiview_config::TrackCapacity::AtMost(0),
            ),
            codec_name: String::new(),
        },
    ]);
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let outcomes = adapter.subscribe_outcomes().unwrap();
    assert!(
        adapter.plan("zz-first", &RoutedFeed::Program).is_err(),
        "an unroutable kind is refused at plan"
    );
    assert!(adapter.plan("output-0", &RoutedFeed::Program).is_err());
    let cost = adapter
        .plan("renamed", &RoutedFeed::Source("x".into()))
        .unwrap();
    assert!(cost.needs_encoder && cost.fits(), "{cost:?}");
    assert!(
        !adapter
            .plan("renamed", &RoutedFeed::Program)
            .unwrap()
            .needs_encoder
    );
    adapter
        .try_take(OutputTakeRequest {
            operation_id: "op-1".into(),
            output: "renamed".into(),
            video: Some(RoutedFeed::Program),
            audio: None,
            layout: None,
            principal: "p".into(),
        })
        .unwrap();
    let mut d = dispatcher(3);
    r.on_tick(0, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
        .unwrap();
    let got = outcomes
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert_eq!(got.output, "renamed");
    assert_eq!(got.operation_id, "op-1");
    assert_eq!(got.outcome, "applied");
    let live = adapter.snapshot().unwrap();
    assert!(live.outputs.contains_key("renamed") && live.outputs.contains_key("zz-first"));
    assert_eq!(
        live.outputs.len(),
        2,
        "the internal anchor is never exposed"
    );
}

/// A live encoder that, once `die` is set, panics on its next encode or
/// (with `block`) blocks in it forever (until the test drops `release`).
struct Dying {
    inner: FakeEnc,
    die: Arc<AtomicBool>,
    block: Option<Mutex<Receiver<()>>>,
}

impl VideoEncodeWorker for Dying {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        if self.die.load(Ordering::SeqCst) {
            if let Some(gate) = &self.block {
                let _ = gate.lock().unwrap().recv();
            } else {
                panic!("injected live encoder panic");
            }
        }
        self.inner.encode(item)
    }
    fn reorder_bound(&self) -> ReorderBound {
        ReorderBound::NoReorder
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        Ok(Vec::new())
    }
    fn force_keyframe(&mut self) {
        self.inner.force_keyframe();
    }
}

impl LiveEncoder for Dying {
    fn start_at(&mut self, t0: u64) {
        self.inner.start_at(t0);
    }
    fn time_base(&self) -> Rational {
        Rational::new(1, 5)
    }
    fn move_gate(&self) -> MoveGate {
        self.inner.move_gate()
    }
}

/// U: drive a take onto a live encoder, make it die after the move (panic
/// or block), and assert the output falls back to Program with
/// Fallback(EncoderFailed) within `bound` ticks of the death, Program windows
/// of the other output contiguous throughout.
fn a_dying_live_encoder_falls_back(block: bool, bound: u64) {
    let (release, gate) = mpsc::channel::<()>();
    let mut gate = Some(gate);
    let die = Arc::new(AtomicBool::new(false));
    let kill = Arc::clone(&die);
    let open: OpenFn = Box::new(move |_| {
        let e: Box<dyn LiveEncoder> = Box::new(Dying {
            inner: FakeEnc {
                forced: false,
                encoded: Arc::new(AtomicUsize::new(0)),
            },
            die: Arc::clone(&die),
            block: if block {
                gate.take().map(Mutex::new)
            } else {
                None
            },
        });
        Ok(e)
    });
    let mut x = harness(2, 6, Some(open));
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("a", 1, src())).unwrap();
    let mut t = 5;
    let mut applied = false;
    let mut attempts = 1;
    // Same bound as the other end-to-end takes; a take refused on a loaded
    // host (its encoder not ready in time) is retried, at most 3 times.
    while t < 5 + 3 * OPEN_DEADLINE_TICKS && !applied {
        x.tick(t);
        let results = x.results();
        applied = results.contains(&TakeResult::Applied);
        if !applied && attempts < 3 && results.iter().any(|r| matches!(r, TakeResult::Refused(_))) {
            attempts += 1;
            x.h.try_take(take("a", 1, src())).unwrap();
        }
        t += 1;
    }
    assert!(applied, "the take applied before the encoder died");
    assert_eq!(x.d.binding_video_key(1), Some(1));
    x.settle = std::time::Duration::ZERO;
    kill.store(true, Ordering::SeqCst);
    if !block {
        // Tick once so the worker gets a frame, then wait (wall clock, not
        // ticks: the host may be loaded) for its thread to have ended, so
        // the detection below is the ended-worker path, not the wedge rule.
        x.tick(t);
        t += 1;
        let waited = Instant::now();
        while !x
            .r
            .dynamic
            .iter()
            .all(|d| d.worker.as_ref().is_none_or(RenditionWorker::is_finished))
            && waited.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    let mut fell = None;
    let start = t;
    while t < start + bound && fell.is_none() {
        x.tick(t);
        if x.results()
            .contains(&TakeResult::Fallback(FallbackReason::EncoderFailed))
        {
            fell = Some(t);
        }
        t += 1;
    }
    let fell = fell.expect("Fallback(EncoderFailed) within the bound");
    // The fallback lands at the next Program RAP (gop 5).
    for t in fell + 1..fell + 8 {
        x.tick(t);
    }
    assert_eq!(x.d.binding_video_key(1), Some(0), "back on Program");
    assert_eq!(x.h.snapshot().dead_encoders, 1);
    assert_eq!(x.h.snapshot().dynamic_encoders_live, 0);
    let o0: Vec<i64> = x
        .windows_of(0)
        .iter()
        .filter_map(|w| w.first().map(|p| p.0))
        .collect();
    assert!(
        o0.windows(2).all(|w| w[1] == w[0] + 1) && o0.len() + 2 >= usize::try_from(fell).unwrap(),
        "Program windows contiguous: {o0:?}"
    );
    drop(release);
}

/// U (HIGH): a live encoder that panics after the move is detected (worker ended), its key closed, the output back on Program.
#[test]
fn a_panicking_live_encoder_falls_back_to_program() {
    // Detected on the first tick after the worker ended (never the 90-tick
    // wedge rule).
    a_dying_live_encoder_falls_back(false, 3);
}

/// U (HIGH): a live encoder that blocks forever in encode (wedged) is closed
/// after `WEDGED_ENCODER_TICKS` offered ticks without an event.
#[test]
fn a_wedged_live_encoder_falls_back_to_program() {
    a_dying_live_encoder_falls_back(true, u64::from(WEDGED_ENCODER_TICKS) + 20);
}

/// A live encoder recording the canvas pointer of every tick it encodes.
struct PtrEnc {
    forced: bool,
    seen: Arc<Mutex<Vec<(u64, usize)>>>,
}

impl VideoEncodeWorker for PtrEnc {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        self.seen
            .lock()
            .unwrap()
            .push((item.tick, Arc::as_ptr(&item.canvas).addr()));
        let key = std::mem::take(&mut self.forced);
        Ok(vec![pkt(item.tick, key)])
    }
    fn reorder_bound(&self) -> ReorderBound {
        ReorderBound::NoReorder
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        Ok(Vec::new())
    }
    fn force_keyframe(&mut self) {
        self.forced = true;
    }
}

impl LiveEncoder for PtrEnc {
    fn start_at(&mut self, _t0: u64) {
        self.forced = true;
    }
    fn time_base(&self) -> Rational {
        Rational::new(1, 5)
    }
    fn move_gate(&self) -> MoveGate {
        Box::new(|p| p.is_keyframe() && p.len() == 77)
    }
}

/// The (tick, canvas address) pairs a [`PtrEnc`] encoded.
type SeenPtrs = Arc<Mutex<Vec<(u64, usize)>>>;

fn ptr_harness(outputs: usize) -> (Harness, SeenPtrs) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let rec = Arc::clone(&seen);
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(PtrEnc {
            forced: false,
            seen: Arc::clone(&rec),
        });
        Ok(enc)
    });
    (harness_with(outputs, 6, Some(open), true), seen)
}

fn apply(x: &mut Harness, from: u64, op: &str) -> (u64, u64) {
    for t in from..from + OPEN_DEADLINE_TICKS {
        x.tick(t);
        if let Some(o) = x.outcomes.try_iter().next() {
            assert_eq!(o.operation_id, op, "unexpected outcome {o:?}");
            assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
            return (o.tick, t + 1);
        }
    }
    panic!("{op} never applied");
}

/// ADR-0108 slice 2 (§2.5): a take to Clean opens one live encoder fed
/// exactly the pre-bake canvases handed to `publish_clean` (same `Arc`, the
/// frame of the same tick), applies at a RAP, and never wakes the aux thread.
#[test]
fn a_take_to_clean_feeds_the_pre_bake_canvas_and_never_wakes_aux() {
    let (mut x, seen) = ptr_harness(2);
    for t in 0..5 {
        x.tick(t);
    }
    assert!(!x.r.clean_active && x.r.slot(&PictureBus::Clean).is_none());
    assert!(
        seen.lock().unwrap().is_empty(),
        "no Clean take: publish_clean stores nothing and nothing opens"
    );
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    let (at, now) = apply(&mut x, 5, "c");
    assert_eq!(x.d.video_key_count(), 2, "+1 encoder for Clean");
    assert_eq!(x.d.binding_video_key(1), Some(1));
    assert_eq!(
        x.d.binding_video_key(0),
        Some(0),
        "output 0 stays on Program"
    );
    let o1 = x.windows_of(1);
    let first = o1
        .iter()
        .find(|w| w.first().is_some_and(|p| p.0 == i64::try_from(at).unwrap()))
        .unwrap();
    assert!(
        first[0].1,
        "the first packet on Clean is a self-contained RAP"
    );
    for t in now..now + 20 {
        x.tick(t);
    }
    // Let the worker drain what it was offered.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.len() >= 20,
        "the Clean encoder was fed: {}",
        seen.len()
    );
    for (tick, ptr) in &seen {
        let published = x
            .clean
            .iter()
            .find(|(t, _)| t == tick)
            .map(|(_, c)| Arc::as_ptr(c).addr());
        assert_eq!(
            published,
            Some(*ptr),
            "tick {tick}: the encoder got exactly the canvas published for that tick"
        );
    }
    assert!(
        !x.aux_active.load(Ordering::Acquire),
        "only Clean routed: the aux send gate stays closed"
    );
    assert_eq!(x.aux_sent.load(Ordering::Relaxed), 0, "no aux tick sent");
    assert_eq!(
        x.h.snapshot().outputs[1].bus,
        "clean",
        "readback names the Clean bus"
    );
}

/// The aux thread failing never moves an output off Clean (Clean is fed by
/// the bake consumer, not by the aux thread).
#[test]
fn an_aux_failure_never_moves_an_output_off_clean() {
    let (mut x, _seen) = ptr_harness(2);
    x.tick(0);
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    let (_, mut now) = apply(&mut x, 1, "c");
    x.failed.store(true, Ordering::Release);
    for _ in 0..30 {
        x.tick(now);
        now += 1;
    }
    assert_eq!(x.results(), Vec::new(), "no Fallback outcome");
    assert_eq!(x.d.binding_video_key(1), Some(1), "still on the Clean key");
    assert_eq!(x.h.snapshot().outputs[1].bus, "clean");
}

/// ADR-0113 K4: the router shares the switcher's Clean / DSK gate. A Clean
/// take already queued when a run-time `keyer_set` reserves a DSK is
/// refused at the drain, and the handle's plan sees the same gate.
#[test]
fn a_clean_take_is_refused_at_the_drain_once_the_shared_dsk_cell_is_set() {
    let (mut x, _seen) = ptr_harness(2);
    x.tick(0);
    let gate = multiview_engine::clean_gate::CleanDskGate::new();
    x.r.set_clean_gate(Arc::clone(&gate));
    let h = x.h.clone().with_clean_gate(Arc::clone(&gate));
    assert!(!h.dsk_defined());
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    let _dsk = gate.try_reserve_dsk().unwrap();
    assert!(h.dsk_defined(), "the handle reads the shared gate");
    x.tick(1);
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::Unroutable)]
    );
    assert_ne!(x.h.snapshot().outputs[1].bus, "clean");
}

/// Clean without an M/E is unroutable (like Preview).
#[test]
fn clean_without_a_switcher_is_refused() {
    let mut x = harness(2, 6, None);
    x.tick(0);
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    x.tick(1);
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::Unroutable)]
    );
}

/// ADR-0122: the plan admits from the GPU sample, not from a compiled
/// count. A sample at its ceiling refuses a new picture and still admits
/// the picture that is already encoded. No sample admits. The physical
/// worker count is readback only.
#[test]
fn a_retiring_codec_still_counts_in_plan_and_live_capacity() {
    use multiview_control::output_routing::{OutputRouting, RoutedFeed};
    use std::sync::atomic::AtomicUsize;
    let _clear = GpuSampleGuard;
    let mut x = harness(1, 6, None);
    let physical = Arc::new(AtomicUsize::new(1));
    let h =
        x.h.clone()
            .with_physical_encoders(Arc::clone(&physical))
            .with_outputs(vec![RunOutput {
                id: Some("a".into()),
                settings: 0,
                feed_format: None,
                base_format: None,
                routable: true,
                program_audio: true,
                audio_capability: multiview_config::OutputAudioCapability::new(
                    multiview_config::TrackDelivery::None,
                    multiview_config::TrackCapacity::AtMost(0),
                ),
                codec_name: String::new(),
            }]);
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(slot);
    x.tick(0);
    let cam = RoutedFeed::Source("cam".into());
    // No sample: a new encode is admitted, and the open result stands.
    assert!(adapter.plan("a", &cam).unwrap().fits());
    crate::system_metrics::store_gpu_sample(vec![gpu_at_ceiling()]);
    let full = adapter.plan("a", &cam).unwrap();
    assert!(!full.fits(), "every reporting GPU is at its ceiling");
    assert!(full.encoder_full);
    assert_eq!(full.sessions_max, Some(1));
    assert!(adapter.plan("a", &RoutedFeed::Program).unwrap().fits());
    // No new tick: a reaper can finish between two calls. The count is
    // readback, not the admit decision.
    physical.store(1, std::sync::atomic::Ordering::Release);
    x.h.try_take(take("to-src", 0, src())).unwrap();
    let _ = apply(&mut x, 1, "to-src");
    assert_eq!(adapter.snapshot().unwrap().sessions_in_use, 1);
    // The live key is shared, so it fits even while the sample is full.
    assert!(
        adapter.plan("a", &cam).unwrap().fits(),
        "the live key still shares"
    );
    assert!(!adapter
        .plan("a", &RoutedFeed::Source("cam2".into()))
        .unwrap()
        .fits());
    // One GPU with room is enough, even when another is at its ceiling.
    let mut room = gpu_at_ceiling();
    room.id = "room".to_owned();
    room.encoder_sessions = Some(0);
    room.encoder_session_ceiling = Some(8);
    crate::system_metrics::store_gpu_sample(vec![gpu_at_ceiling(), room]);
    assert!(adapter
        .plan("a", &RoutedFeed::Source("cam2".into()))
        .unwrap()
        .fits());
}

/// A GPU sample whose only encoder session is in use.
fn gpu_at_ceiling() -> multiview_events::GpuMetrics {
    multiview_events::GpuMetrics {
        id: "full".to_owned(),
        vendor: multiview_events::GpuVendor::Nvidia,
        name: None,
        compute_util: 0.0,
        mem_used_bytes: 0,
        mem_total_bytes: 0,
        encoder_util: None,
        decoder_util: None,
        encoder_sessions: Some(1),
        encoder_session_ceiling: Some(1),
        self_compute_util: None,
        self_encoder_util: None,
        self_decoder_util: None,
        self_mem_used_bytes: None,
        self_encoder_sessions: None,
    }
}

/// Clears the process-wide GPU sample when the test ends, so a later
/// test still sees "no sample" and admits.
struct GpuSampleGuard;

impl Drop for GpuSampleGuard {
    fn drop(&mut self) {
        crate::system_metrics::store_gpu_sample(Vec::new());
    }
}

/// ADR-0122: three different callers each open one encode while the
/// injected opener allows it. The next open is refused when the opener
/// says the encoder is full, and that refusal is capacity, not
/// encoder-not-ready. A caller who already holds an encode is not the
/// reason a later caller is refused.
#[test]
fn three_callers_open_while_the_encoder_has_room_and_the_next_is_refused() {
    let opens = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&opens);
    let open: OpenFn = Box::new(move |_| {
        let n = counted.fetch_add(1, Ordering::SeqCst);
        if n >= 3 {
            return Err(OpenError::GpuFull);
        }
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::new(AtomicUsize::new(0)),
        });
        Ok(enc)
    });
    // Clean needs the switcher. It is always fresh and takes its own
    // encoder, unlike Program, which rides the base key.
    let mut x = harness_with(4, 6, Some(open), true);
    let callers = ["boot", "cast", "office"];
    let pictures = [src(), cam2(), PictureBus::Clean];
    let mut t = 0_u64;
    for (i, (who, bus)) in callers.iter().zip(pictures).enumerate() {
        let mut take = take(who, i, bus);
        take.principal = (*who).to_owned();
        x.h.try_take(take).unwrap();
        let mut applied = false;
        for _ in 0..80 {
            x.tick(t);
            t += 1;
            if x.results().contains(&TakeResult::Applied) {
                applied = true;
                break;
            }
        }
        assert!(
            applied,
            "{who} did not apply; results {:?} opens {}",
            x.results(),
            opens.load(Ordering::SeqCst)
        );
    }
    assert_eq!(opens.load(Ordering::SeqCst), 3, "three distinct encodes");
    assert_eq!(x.r.dynamic.len(), 3);
    let mut fourth = take("fourth", 3, PictureBus::Source("cam3".to_owned()));
    fourth.principal = "fourth".to_owned();
    x.h.try_take(fourth).unwrap();
    let mut refused = None;
    for _ in 0..80 {
        x.tick(t);
        t += 1;
        refused = x
            .results()
            .into_iter()
            .find(|r| *r == TakeResult::Refused(RefuseReason::Capacity));
        if refused.is_some() {
            break;
        }
    }
    assert!(
        refused.is_some(),
        "a full encoder is capacity, not encoder-not-ready"
    );
    assert_eq!(x.r.dynamic.len(), 3, "the refused open added no key");
}

/// The driver names a full encoder in the open error. Current drivers report
/// no session ceiling, so that text is the capacity decision (ADR-0122). A
/// missing codec uses neither string and stays encoder-not-ready.
#[test]
fn the_drivers_own_refusal_is_capacity_and_a_missing_codec_is_not() {
    let memory = "failed to open encoder: Cannot allocate memory";
    let device = "failed to open encoder: Generic error in an external library";
    let missing = "failed to open encoder: codec not found";
    assert_eq!(OpenError::classify(memory), OpenError::GpuFull);
    assert_eq!(OpenError::classify(device), OpenError::GpuFull);
    assert!(matches!(OpenError::classify(missing), OpenError::Failed(_)));
    // The same words through the opener's string boundary.
    assert_eq!(OpenError::from(memory.to_owned()), OpenError::GpuFull);

    let reason = Arc::new(memory.to_owned());
    let open: OpenFn = Box::new(move |_| Err(OpenError::classify(&reason)));
    let mut x = harness(1, 6, Some(open));
    x.h.try_take(take("cast", 0, src())).unwrap();
    let mut refused = None;
    for t in 0..80 {
        x.tick(t);
        refused = x
            .results()
            .into_iter()
            .find(|r| *r == TakeResult::Refused(RefuseReason::Capacity));
        if refused.is_some() {
            break;
        }
    }
    assert!(
        refused.is_some(),
        "the driver's out-of-memory answer is capacity, got {:?}",
        x.results()
    );
    assert!(x.r.dynamic.is_empty(), "the refused open added no key");
}

#[test]
fn the_plan_counts_a_lingering_encoder_as_plus_zero() {
    use multiview_control::output_routing::{OutputRouting, RoutedFeed};
    let mut x = harness(2, 6, None);
    let h = x.h.clone().with_outputs(vec![
        RunOutput {
            id: Some("a".into()),
            settings: 0,
            feed_format: None,
            base_format: None,
            routable: true,
            program_audio: true,
            audio_capability: multiview_config::OutputAudioCapability::new(
                multiview_config::TrackDelivery::None,
                multiview_config::TrackCapacity::AtMost(0),
            ),
            codec_name: String::new(),
        },
        RunOutput {
            id: Some("b".into()),
            settings: 0,
            feed_format: None,
            base_format: None,
            routable: true,
            program_audio: true,
            audio_capability: multiview_config::OutputAudioCapability::new(
                multiview_config::TrackDelivery::None,
                multiview_config::TrackCapacity::AtMost(0),
            ),
            codec_name: String::new(),
        },
    ]);
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let cam = RoutedFeed::Source("cam".into());
    x.tick(0);
    assert!(
        adapter.plan("b", &cam).unwrap().needs_encoder,
        "+1 at first"
    );
    x.h.try_take(take("to-src", 1, src())).unwrap();
    let (_, now) = apply(&mut x, 1, "to-src");
    x.h.try_take(take("back", 1, PictureBus::Program)).unwrap();
    let (_, now) = apply(&mut x, now, "back");
    assert_eq!(x.h.snapshot().dynamic_encoders_live, 1, "lingering");
    assert_eq!(
        x.h.snapshot().live_keys,
        vec![("src:cam".to_owned(), 0)],
        "the lingering key is published"
    );
    assert!(
        !adapter.plan("b", &cam).unwrap().needs_encoder,
        "a lingering encoder is reused: +0"
    );
    assert!(
        !adapter.plan("a", &cam).unwrap().needs_encoder,
        "same settings on the other output: +0 too"
    );
    for t in now..=now + LINGER_TICKS + 1 {
        x.tick(t);
    }
    assert_eq!(x.h.snapshot().dynamic_encoders_live, 0, "closed");
    assert_eq!(x.h.snapshot().live_keys, Vec::<(String, usize)>::new());
    assert!(
        adapter.plan("b", &cam).unwrap().needs_encoder,
        "after the linger closed: +1"
    );
}

// ---------------------------------------------------------------------------
// ADR-0108 slice 2: explicit per-output audio (router + real AAC encoders).
// ---------------------------------------------------------------------------

use multiview_audio::cadence::SampleClock;
use multiview_audio::crossfade::{grid_ceil, TakeCrossfade, AAC_FRAME_SAMPLES};
use multiview_audio::format::{AudioBlock, AudioFormat};
use std::sync::atomic::AtomicU32;

const NTSC: Rational = Rational::new(30_000, 1_001);

/// The program mix: a stationary 440 Hz tone at 0.3.
fn prog(n: u64) -> f32 {
    let t = f32::from(u16::try_from(n % 48_000).unwrap()) / 48_000.0;
    0.3 * (std::f32::consts::TAU * 440.0 * t).sin()
}

/// A program that carries `bars` (for a mix-minus return excluding it).
fn prog_and_bars(n: u64) -> f32 {
    prog(n) + bars(n)
}

/// The `bars` source: a stationary 1 kHz tone at 0.5.
fn bars(n: u64) -> f32 {
    let t = f32::from(u16::try_from(n % 48_000).unwrap()) / 48_000.0;
    0.5 * (std::f32::consts::TAU * 1_000.0 * t).sin()
}

fn audio_only(op: &str, output: usize, choice: AudioChoice) -> OutputTake {
    OutputTake {
        operation_id: op.to_owned(),
        output_index: output,
        bus: None,
        audio: Some(choice),
        principal: "p".to_owned(),
    }
}

fn bars_src() -> AudioChoice {
    AudioChoice::Source("bars".to_owned())
}

/// A router with program audio over a real dispatcher: a real program AAC
/// encoder feeds the shared stage, real private buses feed theirs.
struct AudioHarness {
    r: OutputRouter,
    h: OutputRoutingHandle,
    d: RenditionDispatcher,
    rec: Rec,
    outcomes: Receiver<TakeOutcome>,
    program: multiview_output::AudioRenditionEncoder,
    tb: Rational,
    clock: SampleClock,
    cadence: Rational,
    gain: Arc<AtomicU32>,
    bars_live: bool,
    feed_max: std::time::Duration,
    /// The longest whole consumer step (router tick, routed-audio feed and
    /// program-audio dispatch; the simulated encode sleep excluded).
    step_max: std::time::Duration,
    /// Per-tick wall-clock bound of [`settle_workers`].
    settle: std::time::Duration,
    store: Arc<TileStore<Nv12Image>>,
    base_force: Arc<AtomicU64>,
    tap: crate::routing_audio::AudioTapCell,
    others: Vec<TakeOutcome>,
    /// #1070: with a return output, the program block is `prog + bars` and
    /// return 0 is `prog` alone (bars excluded).
    with_return: bool,
}

fn audio_harness(outputs: usize, cadence: Rational, open: OpenFn) -> AudioHarness {
    let config = multiview_output::AudioEncodeConfig::aac(48_000, 2, 128_000);
    let program = multiview_output::AudioRenditionEncoder::new(&config).unwrap();
    let tb = program.time_base();
    let store = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
    let lookup = Arc::clone(&store);
    let base_force = Arc::new(AtomicU64::new(NO_FORCE));
    let (mut r, h) = OutputRouter::new(
        RouterConfig {
            cadence,
            gop: 5,
            base_keys: vec![0; outputs],
            base_force: vec![Arc::clone(&base_force)],
            has_preview: false,
            formats: Vec::new(),
            max_aux_canvases: DEFAULT_MAX_AUX_CANVASES,
            boot_retry: BootRetryPolicy::default(),
            live_reset: Vec::new(),
            passthrough: Vec::new(),
            follows: Vec::new(),
        },
        AuxWiring {
            feeds: Arc::new(SwapCell::from_pointee(Vec::new())),
            active: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            dropped: Arc::new(AtomicU64::new(0)),
            sent: Arc::new(AtomicU64::new(0)),
            stores: Arc::new(move |id: &str| (id == "cam").then(|| Arc::clone(&lookup))),
            preview_selection: None,
            halved: Arc::new(AtomicBool::new(false)),
            sizing: None,
            source_sizing: None,
        },
        open,
    )
    .unwrap();
    let gain = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
    let g = Arc::clone(&gain);
    r.enable_audio(
        config,
        program.codec_params().codec_config_bytes(),
        Arc::new(move |id: &str| {
            if id == "bars" {
                f32::from_bits(g.load(Ordering::Acquire))
            } else {
                1.0
            }
        }),
    );
    let d = RenditionDispatcher::new(DispatchConfig {
        video_count: 1,
        audio_count: 1,
        video_time_base: vec![DtsTimeBase {
            num: cadence.den,
            den: cadence.num,
        }],
        audio_time_base: vec![DtsTimeBase {
            num: tb.num,
            den: tb.den,
        }],
        bindings: (0..outputs)
            .map(|i| BindingConfig {
                output_index: i,
                video_key: Some(0),
                audio_tracks: vec![0],
                program_stage: 0,
                inband_parameter_changes_ok: true,
                follows: None,
            })
            .collect(),
        first_tick: 0,
        cadence,
        video_move_gates: vec![Some(Box::new(|p: &EncodedPacket| p.is_keyframe()))],
    })
    .unwrap();
    let outcomes = h.outcomes().unwrap();
    let tap = Arc::clone(&h.audio_tap);
    AudioHarness {
        r,
        h,
        d,
        rec: Rec::default(),
        outcomes,
        program,
        tb,
        clock: SampleClock::new(48_000, cadence),
        cadence,
        gain,
        bars_live: true,
        feed_max: std::time::Duration::ZERO,
        step_max: std::time::Duration::ZERO,
        settle: SETTLE_BOUND,
        store,
        base_force,
        tap,
        others: Vec::new(),
        with_return: false,
    }
}

impl AudioHarness {
    fn boundary_ns(&self, tick: u64) -> i128 {
        i128::from(tick) * i128::from(self.cadence.den) * 1_000_000_000
            / i128::from(self.cadence.num)
    }

    fn media(&self, tick: u64) -> MediaTime {
        MediaTime::from_nanos(i64::try_from(self.boundary_ns(tick)).unwrap())
    }

    fn block(&self, tick: u64, f: fn(u64) -> f32) -> AudioBlock {
        let (a, b) = (self.clock.total_at(tick), self.clock.total_at(tick + 1));
        AudioBlock::from_interleaved(
            AudioFormat::new(48_000, multiview_audio::ChannelLayout::Stereo),
            (a..b).flat_map(|n| [f(n), f(n)]).collect(),
        )
        .unwrap()
    }

    /// One Program tick in the pipeline's order.
    fn tick(&mut self, t: u64) {
        let step = Instant::now();
        self.r
            .drain_live_events(&mut self.d, &mut self.rec)
            .unwrap();
        if let Some(prev) = t.checked_sub(1) {
            let forced = take_force(&self.base_force, prev);
            self.d
                .dispatch(
                    DispatchEvent::Video {
                        key_index: 0,
                        tick: prev,
                        timebase: Rational::new(self.cadence.den, self.cadence.num),
                        packets: vec![pkt(prev, forced || prev % 5 == 0)],
                        watermark: Some(crate::rendition_workers::DtsWatermark {
                            complete_before_ns: self.boundary_ns(prev + 1),
                        }),
                    },
                    Instant::now(),
                    &mut self.rec,
                )
                .unwrap();
        }
        let frame = Nv12Image::solid(16, 16, 16, 128, 128, CanvasColor::default().output_tag());
        self.store.publish(frame.unwrap(), self.media(t));
        if let Some(slot) = self.r.slot(&src()) {
            slot.latest
                .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                    tick: t,
                    generation: 1,
                    frame: canvas(),
                })));
        }
        self.r
            .on_tick(t, self.media(t), &mut self.d, &mut self.rec)
            .unwrap();
        let program = if self.with_return {
            self.block(t, prog_and_bars)
        } else {
            self.block(t, prog)
        };
        let tone = self.block(t, bars);
        let inputs: Vec<(&str, &AudioBlock)> = if self.bars_live {
            vec![("bars", &tone)]
        } else {
            Vec::new()
        };
        let started = Instant::now();
        let returns = self.returns_of(t);
        let returns: Vec<&[f32]> = returns.iter().map(Vec::as_slice).collect();
        self.r
            .feed_audio(t, &program, &inputs, &returns, &mut self.d);
        self.feed_max = self.feed_max.max(started.elapsed());
        self.r.tap_program_audio(t, &program);
        let packets = self
            .program
            .encode_interleaved(program.interleaved(), program.frame_count())
            .unwrap();
        let wm = packets.last().and_then(|p| {
            crate::rendition_workers::next_frame_lower_bound_ns(p.pts()?, 1024, 48_000)
        });
        self.d
            .dispatch(
                DispatchEvent::Audio {
                    tick: t,
                    timebases: vec![self.tb],
                    packets,
                    watermarks: vec![wm],
                },
                Instant::now(),
                &mut self.rec,
            )
            .unwrap();
        self.step_max = self.step_max.max(step.elapsed());
        // The private encode threads run within the tick period.
        std::thread::sleep(std::time::Duration::from_millis(3));
        settle_workers(&self.r, self.settle);
    }

    /// Tick from `from` until the outcome of `op` arrives (other outcomes
    /// are kept in `others`); returns it and the next tick.
    fn until(&mut self, from: u64, op: &str, max: u64) -> (TakeOutcome, u64) {
        for t in from..from + max {
            self.tick(t);
            for o in self.outcomes.try_iter().collect::<Vec<_>>() {
                if o.operation_id == op {
                    return (o, t + 1);
                }
                self.others.push(o);
            }
        }
        panic!("no outcome for {op} within {max} ticks");
    }

    /// This tick's mix-minus returns: return 0 is `prog` (bars excluded).
    fn returns_of(&self, t: u64) -> Vec<Vec<f32>> {
        if self.with_return {
            vec![self.block(t, prog).interleaved().to_vec()]
        } else {
            Vec::new()
        }
    }

    fn run(&mut self, from: u64, n: u64) -> u64 {
        for t in from..from + n {
            self.tick(t);
        }
        from + n
    }

    fn audio_pts(&self, o: usize) -> Vec<i64> {
        self.rec
            .audio
            .iter()
            .filter(|(i, _)| *i == o)
            .map(|(_, p)| p.pts().unwrap())
            .collect()
    }

    fn audio_packets(&self, o: usize) -> Vec<&EncodedPacket> {
        self.rec
            .audio
            .iter()
            .filter(|(i, _)| *i == o)
            .map(|(_, p)| p)
            .collect()
    }

    /// Output `o`'s private-bus PCM (left channel) by absolute sample, from
    /// the tap; asserts the fed blocks are contiguous.
    fn private_left(&self, o: usize) -> std::collections::BTreeMap<u64, f32> {
        let tap = self.tap.lock().unwrap();
        let mut out = std::collections::BTreeMap::new();
        let mut next: Option<u64> = None;
        for (output, start, pcm) in &tap.private {
            if *output != o {
                continue;
            }
            if let Some(n) = next {
                // A new bus may start later (after a close), never overlap.
                assert!(*start >= n, "private PCM overlaps at {start} (< {n})");
            }
            for (i, v) in pcm.chunks(2).enumerate() {
                out.insert(start + u64::try_from(i).unwrap(), v[0]);
            }
            next = Some(start + u64::try_from(pcm.len() / 2).unwrap());
        }
        out
    }
}

/// Every audio packet one AAC frame after the previous one (1024 samples =
/// 1920 units of the 90 kHz MPEG-TS clock), none missing or duplicated.
fn assert_pts_step(pts: &[i64], what: &str) {
    assert!(pts.len() > 4, "{what}: too few audio packets");
    for pair in pts.windows(2) {
        assert_eq!(pair[1] - pair[0], 1024, "{what}: audio PTS step");
        assert_eq!(
            (pair[1] - pair[0]) * 90_000 / 48_000,
            1920,
            "{what}: 90 kHz step"
        );
    }
}

/// A take to `bars` on output 1, then back to Program; returns the drain
/// ticks of both takes and the next tick.
fn tone_and_back(x: &mut AudioHarness) -> (u64, u64, u64) {
    let t = x.run(0, 12);
    x.h.try_take(audio_only("to-bars", 1, bars_src())).unwrap();
    let (o, t2) = x.until(t, "to-bars", 60);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    assert_eq!(o.audio, Some(bars_src()));
    let t3 = x.run(t2, 15);
    x.h.try_take(audio_only("to-program", 1, AudioChoice::Program))
        .unwrap();
    let (o, t4) = x.until(t3, "to-program", 60);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    // Long enough for the return to the shared stream and its close.
    let end = x.run(t4, 20);
    (t, t3, end)
}

/// Integration of #329 boot takes with slice-2 boot audio: a persisted row
/// with a video feed AND an explicit audio feed boots as ONE combined boot
/// take (so the audio-only boot take never supersedes the video one). When
/// that take's video is refused for good, the boot take is given up but its
/// audio is still applied, alone, as `boot:audio:<output index>` — keyed on
/// the OUTPUT INDEX, never by re-parsing the give-up take's `operation_id`
/// (PR #352 round 2): the id below deliberately does NOT name the output
/// index (an HLS config id is a path and can be arbitrarily long and
/// unrelated to the index), yet the re-issued audio id is still
/// `boot:audio:1`.
#[test]
fn a_given_up_combined_boot_take_still_applies_its_audio() {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let t = x.run(0, 6);
    // Preview on a run without a switcher: refused `unroutable` for good. The
    // operation id is a long, unrelated string (as a truncated HLS path
    // would be, under the take-id length cap) to prove `boot_audio_alone`
    // never parses it.
    let long_config_id_take = format!("{BOOT_TAKE_PREFIX}{}", "z".repeat(100));
    x.h.try_take(OutputTake {
        operation_id: long_config_id_take.clone(),
        output_index: 1,
        bus: Some(PictureBus::Preview),
        audio: Some(bars_src()),
        principal: BOOT_PRINCIPAL.to_owned(),
    })
    .unwrap();
    let (o, t) = x.until(t, &format!("{BOOT_AUDIO_TAKE_PREFIX}1"), 60);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    // The router-minted audio id is keyed on the output index (1), not on
    // any substring of the give-up take's (unrelated) operation id.
    assert_eq!(o.operation_id, "boot:audio:1");
    assert!(multiview_control::output_routing::is_boot_take(
        &o.operation_id
    ));
    assert_eq!(o.audio, Some(bars_src()));
    let boot: Vec<_> = x
        .others
        .iter()
        .filter(|o| o.operation_id == long_config_id_take)
        .collect();
    assert_eq!(boot.len(), 1, "{:?}", x.others);
    assert_eq!(
        boot[0].outcome,
        TakeResult::Refused(RefuseReason::Unroutable)
    );
    x.run(t, 4);
    let s = x.h.snapshot();
    assert_eq!(s.boot_takes_given_up, 1);
    assert_eq!(s.boot_takes_pending, 0);
    assert_eq!(s.outputs[1].bus, "program", "the video stays on Program");
    assert_eq!(s.outputs[1].audio_choice, "src:bars");
}

/// Spec G2: the PCM fed to the private bus across a tone -> program fade is
/// continuous, the fade lasts exactly one tick of samples from G, no sample
/// exceeds either side's peak, and the encoded stream keeps one frame per
/// 1024 samples.
#[test]
fn an_audio_only_crossfade_is_sample_continuous_and_one_tick_long() {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let (_, back_tick, _) = tone_and_back(&mut x);
    let fades: Vec<(u64, u64)> = x
        .tap
        .lock()
        .unwrap()
        .fades
        .iter()
        .filter(|f| f.0 == 1)
        .map(|f| (f.1, f.2))
        .collect();
    assert_eq!(fades.len(), 2, "one fade per take: {fades:?}");
    let (g, len) = fades[1];
    assert_eq!(
        g,
        grid_ceil(x.clock.total_at(back_tick), AAC_FRAME_SAMPLES),
        "G = first grid boundary at or after total_at(T)"
    );
    assert_eq!(
        len,
        x.clock.total_at(back_tick + 1) - x.clock.total_at(back_tick),
        "fade length = total_at(T+1) - total_at(T)"
    );
    let pcm = x.private_left(1);
    let step = |a: u64, b: u64| -> f32 {
        (a..b)
            .map(|n| (pcm[&(n + 1)] - pcm[&n]).abs())
            .fold(0.0, f32::max)
    };
    // Steady signals on either side of the fade.
    let s_old = step(g - 3000, g - 1);
    let s_new = step(g + len, g + len + 3000);
    assert!(s_old > 0.06 && s_new > 0.01, "steady steps {s_old} {s_new}");
    for n in g - 3000..g {
        assert!((pcm[&n] - bars(n)).abs() < 1e-6, "tone before G at {n}");
    }
    for n in g + len..g + len + 3000 {
        assert!(
            (pcm[&n] - prog(n)).abs() < 1e-6,
            "program after the fade at {n}"
        );
    }
    // Across the fade: an equal-power pair o·cosθ + n·sinθ moves by at most
    // hypot(o', n') plus the envelope's own slope (π/2 per fade length).
    let fade_step = step(g - 1, g + len + 1);
    let len_f = f32::from(u16::try_from(len).unwrap());
    let bound = s_old.hypot(s_new) + (0.5 + 0.3) * std::f32::consts::FRAC_PI_2 / len_f;
    assert!(
        fade_step <= bound,
        "largest step across the fade {fade_step} > bound {bound} (steady {s_old}, {s_new})"
    );
    let xf = TakeCrossfade { start: g, len };
    for n in g..g + len {
        let peak = bars(n).abs().max(prog(n).abs());
        assert!(pcm[&n].abs() <= peak + 1e-6, "sample {n} above both peaks");
        let (go, gn) = xf.gains(n);
        let want = (bars(n) * go + prog(n) * gn).clamp(-peak, peak);
        assert!((pcm[&n] - want).abs() < 1e-5, "envelope at {n}");
    }
    // The encoded streams: one frame per 1024 samples, the same frames.
    assert_pts_step(&x.audio_pts(1), "output 1");
    assert_pts_step(&x.audio_pts(0), "output 0");
    let (p0, p1) = (x.audio_pts(0), x.audio_pts(1));
    let n = p0.len().min(p1.len());
    assert_eq!(p0[..n], p1[..n], "the same frames on both outputs");
}

fn decode(packets: &[&EncodedPacket]) -> Vec<(i64, Vec<f32>)> {
    let reference = multiview_output::AudioRenditionEncoder::new(
        &multiview_output::AudioEncodeConfig::aac(48_000, 2, 128_000),
    )
    .unwrap();
    let mut decoder = multiview_ffmpeg::StreamAudioDecoder::from_codec_parameters(
        reference.codec_params(),
        reference.time_base(),
    )
    .unwrap();
    packets
        .iter()
        .map(|p| {
            let pcm = decoder.decode_interleaved(p).unwrap();
            (p.pts().unwrap(), pcm.chunks(2).map(|c| c[0]).collect())
        })
        .collect()
}

/// Spec C + G3: back on the program mix, the private bus returns the output
/// to the shared program stream at G' (>= 4 frames after the fade) and
/// closes. Decoded output 1 across G' equals decoded output 0 (shared) within
/// twice the steady-state difference of the two encoders before G', and
/// within one 16-bit LSB once both decoders receive the same packets.
#[test]
fn a_private_bus_back_on_program_returns_to_the_shared_stream() {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let (_, back_tick, _) = tone_and_back(&mut x);
    let snap = x.h.snapshot();
    assert_eq!(snap.audio_buses_live, 0, "{snap:?}");
    assert_eq!(snap.audio.returned, 1, "{snap:?}");
    assert_eq!(snap.audio.failed, 0, "{snap:?}");
    assert_eq!(snap.outputs[1].audio, "program");
    assert_eq!(snap.outputs[1].audio_choice, "program");
    assert_eq!(x.d.binding_audio_key(1), None, "back on the shared stage");
    let tap = x.tap.lock().unwrap();
    let fade = *tap.fades.iter().rev().find(|f| f.0 == 1).unwrap();
    let fade_end = fade.1 + fade.2;
    let (_, g_ret) = *tap.returns.iter().find(|r| r.0 == 1).expect("a return");
    drop(tap);
    assert!(
        g_ret >= fade_end + 4 * 1024,
        "G' {g_ret} >= fade end {fade_end} + 4 frames"
    );
    assert_eq!(g_ret % 1024, 0, "G' on the grid");
    // Within ~85 ms + one fade of the take's tick.
    assert!(
        g_ret - x.clock.total_at(back_tick) <= 4 * 1024 + 2 * 1602 + 2 * 1024,
        "returned late: {g_ret}"
    );
    let d0 = decode(&x.audio_packets(0));
    let d1 = decode(&x.audio_packets(1));
    let g_ret = i64::try_from(g_ret).unwrap();
    let fade_end = i64::try_from(fade_end).unwrap();
    let diff = |from: i64, to: i64| -> (f32, usize) {
        let mut max = 0.0_f32;
        let mut n = 0;
        for ((p0, s0), (p1, s1)) in d0.iter().zip(&d1) {
            assert_eq!(p0, p1);
            if *p0 >= from && *p0 < to {
                for (a, b) in s0.iter().zip(s1) {
                    max = max.max((a - b).abs());
                    n += 1;
                }
            }
        }
        (max, n)
    };
    // Two encoders coding the same PCM, before G': their steady difference.
    let (base, nb) = diff(fade_end + 2048, g_ret);
    assert!(nb >= 1024, "baseline span {nb}");
    let (across, na) = diff(g_ret, g_ret + 2048);
    assert!(na >= 2048, "span after G' {na}");
    assert!(
        across <= 2.0 * base + 1e-4,
        "decoded difference across G' {across} > 2 x steady {base}"
    );
    let (after, nl) = diff(g_ret + 2048, i64::MAX);
    assert!(nl > 0);
    // The same packets from here on: the two decoders' remaining difference
    // is their own float state (measured ~1e-5), far below one 16-bit LSB.
    assert!(after < 3e-5, "the same packets after G': {after}");
    assert_pts_step(&x.audio_pts(1), "output 1 across G'");
}

/// Spec G4 (chaos): a flood of 5,000 audio-only takes alternating Source /
/// Program / None on outputs 1 and 2 as fast as the mailbox accepts. Output
/// 0 (Program) keeps every audio frame and every video window; the mailbox
/// refuses (`TakeBusy`) instead of growing; private buses never exceed the
/// outputs; every output's audio stays one frame per 1024 samples.
#[test]
fn an_audio_take_flood_never_disturbs_program_and_stays_bounded() {
    let mut x = audio_harness(
        3,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let mut t = x.run(0, 8);
    let choices = [bars_src(), AudioChoice::Program, AudioChoice::Silence];
    let (mut sent, mut busy) = (0_usize, 0_usize);
    while sent < 5_000 {
        loop {
            let take = audio_only(
                &format!("f{sent}"),
                1 + sent % 2,
                choices[(sent / 2) % 3].clone(),
            );
            if x.h.try_take(take).is_err() {
                busy += 1;
                break;
            }
            sent += 1;
            if sent == 5_000 {
                break;
            }
        }
        x.tick(t);
        t += 1;
        let live = x.h.snapshot().audio_buses_live;
        assert!(live <= 2, "private buses {live} > routed outputs");
    }
    let end = x.run(t, 40);
    assert!(busy > 0, "the bounded mailbox refused takes");
    let video: Vec<i64> = x.windows_of_video(0);
    let want: Vec<i64> = (0..i64::try_from(video.len()).unwrap()).collect();
    assert_eq!(video, want, "output 0: one video window per tick");
    assert!(
        u64::try_from(video.len()).unwrap() + 8 >= end,
        "windows {} for {end} ticks",
        video.len()
    );
    let p0 = x.audio_pts(0);
    assert_pts_step(&p0, "Program (output 0)");
    let samples = x.clock.total_at(end - 6);
    assert!(
        i64::try_from(p0.len()).unwrap() * 1024 >= i64::try_from(samples).unwrap(),
        "output 0 audio frames {} for {samples} samples",
        p0.len()
    );
    for o in 1..3 {
        let p = x.audio_pts(o);
        assert_pts_step(&p, &format!("output {o}"));
        let n = p.len().min(p0.len());
        assert_eq!(p[..n], p0[..n], "output {o}: the same frames as Program");
    }
    assert!(
        x.feed_max < std::time::Duration::from_millis(50),
        "feed {:?}",
        x.feed_max
    );
}

impl AudioHarness {
    fn windows_of_video(&self, o: usize) -> Vec<i64> {
        self.rec
            .windows
            .iter()
            .filter(|w| w.0 == o)
            .flat_map(|w| w.1.iter().map(|p| p.0))
            .collect()
    }
}

/// Spec G5 (chaos): the routed source dies mid-take (before G) and, on a
/// second take, mid-crossfade. Its audio is silence from then on (no stale
/// repeat): the bus carries exactly the old audio times the falling
/// envelope, then nothing. The takes apply (a source without audio is
/// silence, §5.1); every stream stays continuous.
#[test]
fn a_routed_source_dying_mid_take_and_mid_fade_carries_silence() {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let t = x.run(0, 12);
    // Mid-take: the strip goes away the tick the take is drained, before G.
    x.h.try_take(audio_only("die-a", 1, bars_src())).unwrap();
    x.bars_live = false;
    let (o, t) = x.until(t, "die-a", 60);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    let t = x.run(t, 6);
    let fade_a = *x.tap.lock().unwrap().fades.last().unwrap();
    let pcm = x.private_left(1);
    let xf = TakeCrossfade {
        start: fade_a.1,
        len: fade_a.2,
    };
    for n in fade_a.1..fade_a.1 + fade_a.2 + 2000 {
        let want = prog(n) * xf.gains(n).0;
        assert!(
            (pcm[&n] - want).abs() < 1e-6,
            "mid-take {n}: {} vs {want}",
            pcm[&n]
        );
    }
    // Back to Program, then a second take with the source alive that dies
    // halfway through its fade.
    x.h.try_take(audio_only("back", 1, AudioChoice::Program))
        .unwrap();
    let (_, t) = x.until(t, "back", 60);
    let t = x.run(t, 4);
    x.bars_live = true;
    x.h.try_take(audio_only("die-b", 1, bars_src())).unwrap();
    let mut t = t;
    let mut died_at = None;
    let mut applied = None;
    for _ in 0..60 {
        x.tick(t);
        t += 1;
        let fade = x.tap.lock().unwrap().fades.last().copied();
        if let Some((_, g, len)) = fade.filter(|f| f.1 > fade_a.1) {
            if died_at.is_none() && x.clock.total_at(t) > g {
                // The tick that fed the fade's start: the source dies now.
                x.bars_live = false;
                died_at = Some((x.clock.total_at(t), g, len));
            }
        }
        for o in x.outcomes.try_iter() {
            if o.operation_id == "die-b" {
                applied = Some(o.outcome);
            }
        }
        if applied.is_some() && died_at.is_some() {
            break;
        }
    }
    assert_eq!(applied, Some(TakeResult::Applied));
    let (dead_from, g, len) = died_at.expect("the fade started");
    assert!(dead_from > g && dead_from < g + len, "died mid-fade");
    let t = x.run(t, 4);
    let pcm = x.private_left(1);
    let xf = TakeCrossfade { start: g, len };
    for n in dead_from..g + len + 1000 {
        if !pcm.contains_key(&n) {
            break; // the bus returned and closed
        }
        let want = prog(n) * xf.gains(n).0;
        assert!(
            (pcm[&n] - want).abs() < 1e-6,
            "mid-fade {n}: {} vs {want} (stale tone?)",
            pcm[&n]
        );
    }
    let _ = x.run(t, 2);
    assert_pts_step(&x.audio_pts(0), "Program");
    assert_pts_step(&x.audio_pts(1), "output 1");
    assert_eq!(x.h.snapshot().audio.failed, 0);
}

fn stalled_or_crashing_worker(panic_worker: bool) {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let wait = Arc::new(Mutex::new(wait));
    let wedged = Arc::new(AtomicBool::new(false));
    let wedge = Arc::clone(&wedged);
    x.r.set_audio_worker_hook(Arc::new(move |_job| {
        if !wedge.load(Ordering::Acquire) {
            return;
        }
        assert!(!panic_worker, "injected private-bus worker panic");
        // A wedged worker: never drains its job queue until released.
        let _ = wait.lock().unwrap().recv();
    }));
    // The take applies first: the output is on its private bus (tone).
    let t = x.run(0, 12);
    x.h.try_take(audio_only("tone", 1, bars_src())).unwrap();
    let (o, t) = x.until(t, "tone", 60);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    let t = x.run(t, 2);
    assert_eq!(x.h.snapshot().audio_buses_live, 1);
    assert!(x.d.binding_audio_key(1).is_some(), "on the private bus");
    // Now the worker wedges (or panics) at its next job: never wait on it.
    x.settle = std::time::Duration::ZERO;
    wedged.store(true, Ordering::Release);
    let mut failed_at = None;
    let depth = u64::try_from(crate::routing_audio::PRIVATE_AUDIO_QUEUE).unwrap();
    for k in 0..depth + 4 {
        x.tick(t + k);
        if x.h.snapshot().audio_buses_live == 0 {
            failed_at = Some(k);
            break;
        }
    }
    let k = failed_at.expect("the bus failed");
    assert!(k <= depth + 1, "failed within the queue depth: {k}");
    if !panic_worker {
        // Mechanism (measured): the wedged worker emits nothing, so its
        // dispatcher stage never proves a window; the output's pending FIFO
        // (4 windows) fills and the dispatcher fails that stage alone
        // (`AudioFallback`) at about 4 ticks — before the 8-slot PCM queue
        // would fill (`TrySendError::Full`, the backstop). Either way the
        // bus fails alone and the consumer never waits (timed below).
        assert!(k >= 2, "the bus is not failed before the wedge bites: {k}");
    }
    let t = x.run(t + k + 1, 4);
    let snap = x.h.snapshot();
    assert_eq!(snap.audio.failed, 1, "{snap:?}");
    assert_eq!(x.d.binding_audio_key(1), None, "back on the shared stage");
    assert!(
        x.feed_max < std::time::Duration::from_millis(50),
        "the consumer never waits: {:?}",
        x.feed_max
    );
    assert!(
        x.step_max < std::time::Duration::from_millis(100),
        "the whole consumer step never waits on the wedged worker: {:?}",
        x.step_max
    );
    let _ = x.run(t, 4);
    let o0: Vec<i64> = x
        .rec
        .windows
        .iter()
        .filter(|w| w.0 == 0)
        .filter_map(|w| w.1.first().map(|p| p.0))
        .collect();
    assert!(
        o0.windows(2).all(|w| w[1] == w[0] + 1),
        "Program video keeps one window per tick through the wedge: {o0:?}"
    );
    assert_pts_step(&x.audio_pts(0), "Program");
    assert_pts_step(&x.audio_pts(1), "output 1");
    drop(release);
}

/// Spec G6 (chaos): a wedged private-bus worker fails its bus alone within
/// the queue depth; the output stays on / returns to the shared program
/// stream; the consumer never waits; Program is untouched.
#[test]
fn a_stalled_private_bus_worker_fails_alone_and_never_blocks() {
    stalled_or_crashing_worker(false);
}

/// Spec G6: the same for a panicking private-bus worker.
#[test]
fn a_panicking_private_bus_worker_fails_alone() {
    stalled_or_crashing_worker(true);
}

/// Spec G7: a combined take (video to a source + audio Program) moves the
/// video and keeps the program audio (no private bus); a combined take whose
/// video is refused (feed never fresh) restores the choice and leaves the
/// audio alone.
#[test]
fn a_combined_take_moves_video_with_its_explicit_audio_or_restores_it() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(2, CADENCE, open);
    let t = x.run(0, 5);
    x.h.try_take(OutputTake {
        operation_id: "both".to_owned(),
        output_index: 1,
        bus: Some(src()),
        audio: Some(AudioChoice::Program),
        principal: "p".to_owned(),
    })
    .unwrap();
    let (o, t) = x.until(t, "both", OPEN_DEADLINE_TICKS);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    assert_eq!(o.bus, src());
    assert_eq!(o.audio, Some(AudioChoice::Program));
    let t = x.run(t, 3);
    let snap = x.h.snapshot();
    assert_eq!(snap.outputs[1].bus, "src:cam");
    assert_eq!(snap.outputs[1].audio, "program");
    assert_eq!(snap.outputs[1].audio_choice, "program");
    assert_eq!(snap.audio.opened, 0, "no private bus: {snap:?}");
    // A video take that is never fresh, with audio Source(bars).
    x.h.try_take(OutputTake {
        operation_id: "stale".to_owned(),
        output_index: 1,
        bus: Some(PictureBus::Source("nowhere".to_owned())),
        audio: Some(bars_src()),
        principal: "p".to_owned(),
    })
    .unwrap();
    let (o, _) = x.until(t, "stale", TAKE_PRIME_DEADLINE_TICKS + 2);
    assert_eq!(o.outcome, TakeResult::Refused(RefuseReason::FeedNotFresh));
    assert_eq!(o.audio, Some(AudioChoice::Program), "choice restored");
    let snap = x.h.snapshot();
    assert_eq!(snap.outputs[1].audio_choice, "program");
    assert_eq!(snap.outputs[1].audio, "program");
    assert_eq!(snap.audio_buses_live, 0);
    assert_eq!(snap.audio.opened, 0, "{snap:?}");
}

/// Spec G7 (second half, dispatcher-refused): a combined take whose video
/// move is refused after the audio was installed fades back and restores
/// the previous choice.
#[test]
fn a_superseded_combined_take_restores_the_audio_choice() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(2, CADENCE, open);
    let mut t = x.run(0, 5);
    x.h.try_take(OutputTake {
        operation_id: "combined".to_owned(),
        output_index: 1,
        bus: Some(src()),
        audio: Some(bars_src()),
        principal: "p".to_owned(),
    })
    .unwrap();
    // Wait until the video move is issued (Moving), then supersede it with
    // a video-only take back to Program before it lands.
    let mut moving = false;
    for _ in 0..OPEN_DEADLINE_TICKS {
        x.tick(t);
        t += 1;
        if matches!(
            x.r.outputs[1].pending.as_ref().map(|p| p.phase),
            Some(Phase::Moving(_))
        ) {
            moving = true;
            break;
        }
    }
    assert!(moving, "the video move was issued");
    assert_eq!(x.h.snapshot().outputs[1].audio_choice, "src:bars");
    x.h.try_take(OutputTake {
        operation_id: "cancel".to_owned(),
        output_index: 1,
        bus: Some(PictureBus::Program),
        audio: None,
        principal: "p".to_owned(),
    })
    .unwrap();
    let (o, t) = x.until(t, "cancel", 20);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    let superseded = x
        .others
        .iter()
        .find(|o| o.operation_id == "combined")
        .expect("the combined take ended");
    assert_eq!(superseded.outcome, TakeResult::Superseded);
    let _ = x.run(t, 12);
    let snap = x.h.snapshot();
    assert_eq!(snap.outputs[1].audio_choice, "follow", "choice restored");
    assert_eq!(snap.outputs[1].audio, "program");
    assert_eq!(snap.outputs[1].bus, "program");
}

/// Spec G8: an explicit Source carries its `audio-routing` gain and mute,
/// read live (a change between ticks applies to the next tick's block); a
/// Track choice carries its input's block without the route gain.
#[test]
fn an_explicit_source_follows_the_live_route_gain_and_a_track_does_not() {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    x.gain.store(0.5_f32.to_bits(), Ordering::Release);
    let t = x.run(0, 12);
    x.h.try_take(audio_only("gain", 1, bars_src())).unwrap();
    let (o, t) = x.until(t, "gain", 60);
    assert_eq!(o.outcome, TakeResult::Applied);
    let t = x.run(t, 3);
    let check = |x: &AudioHarness, tick: u64, f: &dyn Fn(u64) -> f32, what: &str| {
        let pcm = x.private_left(1);
        for n in x.clock.total_at(tick)..x.clock.total_at(tick + 1) {
            assert!((pcm[&n] - f(n)).abs() < 1e-6, "{what} at {n}");
        }
    };
    check(&x, t - 1, &|n| bars(n) * 0.5, "gain 0.5");
    x.gain.store(0.25_f32.to_bits(), Ordering::Release);
    x.tick(t);
    check(&x, t, &|n| bars(n) * 0.25, "gain 0.25 on the next tick");
    x.gain.store(0.0_f32.to_bits(), Ordering::Release);
    x.tick(t + 1);
    check(&x, t + 1, &|_| 0.0, "muted");
    x.h.try_take(audio_only(
        "track",
        1,
        AudioChoice::Track {
            name: "eng".to_owned(),
            input: "bars".to_owned(),
        },
    ))
    .unwrap();
    let (o, t) = x.until(t + 2, "track", 60);
    assert_eq!(o.outcome, TakeResult::Applied);
    let t = x.run(t, 3);
    check(&x, t - 1, &bars, "a track is not gained");
    let snap = x.h.snapshot();
    assert_eq!(snap.outputs[1].audio, "track:eng");
    assert_eq!(snap.outputs[1].audio_choice, "track:eng");
}

#[test]
fn fabric_audio_does_not_claim_scheduled_sources_or_returns_to_program() {
    use multiview_control::output_routing::OutputRouting;
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let slot = output_routing_slot();
    let outputs = ["a", "b"].map(|id| RunOutput {
        id: Some(id.to_owned()),
        settings: 0,
        feed_format: None,
        base_format: None,
        routable: true,
        program_audio: true,
        audio_capability: multiview_config::OutputAudioCapability::new(
            multiview_config::TrackDelivery::None,
            multiview_config::TrackCapacity::AtMost(0),
        ),
        codec_name: String::new(),
    });
    slot.store(Some(Arc::new(x.h.clone().with_outputs(outputs.into()))));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(slot);
    let fabric = || {
        adapter
            .snapshot_for_fabric(None, None, None)
            .unwrap()
            .outputs["b"]
            .audio
            .clone()
    };
    let mut t = x.run(0, 12);
    assert_eq!(x.h.snapshot().outputs[1].fabric_audio(), "program");
    assert_eq!(fabric().as_deref(), Some("program"));
    for (op, choice, target) in [
        ("source", bars_src(), "src:bars"),
        ("return", AudioChoice::Program, "program"),
    ] {
        x.h.try_take(audio_only(op, 1, choice)).unwrap();
        x.tick(t);
        let snapshot = x.h.snapshot();
        assert_eq!(
            snapshot.outputs[1].audio, target,
            "planner keeps its scheduled label"
        );
        assert_eq!(snapshot.outputs[1].fabric_audio(), "transition");
        assert_eq!(
            adapter.snapshot().unwrap().outputs["b"].audio.as_deref(),
            Some(target)
        );
        assert_eq!(fabric().as_deref(), Some("transition"));
        let (outcome, next) = x.until(t + 1, op, 60);
        assert_eq!(outcome.outcome, TakeResult::Applied);
        t = x.run(next, 12);
        assert_eq!(x.h.snapshot().outputs[1].fabric_audio(), target);
        assert_eq!(fabric().as_deref(), Some(target));
    }
}

/// Source-tally review item 3: once a fade is staged the carried label
/// already names its destination, so the source it fades from is published
/// as `audio_outgoing` (still heard) until the fade lands, then cleared.
#[test]
fn a_staged_audio_fade_publishes_its_outgoing_source_until_it_lands() {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let mut t = x.run(0, 12);
    assert_eq!(
        x.h.snapshot().outputs[1].audio_outgoing,
        Vec::<String>::new()
    );
    for (op, choice, from, to) in [
        ("source", bars_src(), "program", "src:bars"),
        ("return", AudioChoice::Program, "src:bars", "program"),
    ] {
        x.h.try_take(audio_only(op, 1, choice)).unwrap();
        x.tick(t);
        let view = &x.h.snapshot().outputs[1];
        assert_eq!(view.audio, to);
        assert!(!view.audio_settled, "{op}: the fade is in flight");
        assert_eq!(view.audio_outgoing, vec![from.to_owned()], "{op}");
        let (outcome, next) = x.until(t + 1, op, 60);
        assert_eq!(outcome.outcome, TakeResult::Applied);
        t = x.run(next, 12);
        assert_eq!(
            x.h.snapshot().outputs[1].audio_outgoing,
            Vec::<String>::new(),
            "{op}"
        );
    }
}

/// Lead review item 4: the outgoing label of a real staged fade reaches the
/// tally. The engine fades output `b` from `src:bars` back to `program`;
/// through the control adapter and `routed_outputs`, `bars` stays audible
/// while the fade lands, and only then is no longer heard on `b`.
#[test]
fn a_real_fade_keeps_its_outgoing_source_audible_in_the_tally() {
    use multiview_control::output_routing::OutputRouting;
    use multiview_control::source_tally::{routed_outputs, StoredCells, NOT_IN_LIBRARY};
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let slot = output_routing_slot();
    let outputs = ["a", "b"].map(|id| RunOutput {
        id: Some(id.to_owned()),
        settings: 0,
        feed_format: None,
        base_format: None,
        routable: true,
        program_audio: true,
        audio_capability: multiview_config::OutputAudioCapability::new(
            multiview_config::TrackDelivery::None,
            multiview_config::TrackCapacity::AtMost(0),
        ),
        codec_name: String::new(),
    });
    slot.store(Some(Arc::new(x.h.clone().with_outputs(outputs.into()))));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(slot);
    let heard = |adapter: &crate::output_routing_control::OutputRoutingAdapter| {
        let live = adapter.snapshot().unwrap();
        routed_outputs(&live, None, &std::collections::BTreeMap::new(), &|_| {
            StoredCells::Unreadable(NOT_IN_LIBRARY)
        })["b"]
            .audio
            .clone()
    };
    let t = x.run(0, 12);
    x.h.try_take(audio_only("source", 1, bars_src())).unwrap();
    x.tick(t);
    let (outcome, next) = x.until(t + 1, "source", 60);
    assert_eq!(outcome.outcome, TakeResult::Applied);
    let t = x.run(next, 12);
    assert!(heard(&adapter).contains("bars"));
    x.h.try_take(audio_only("return", 1, AudioChoice::Program))
        .unwrap();
    x.tick(t);
    assert!(
        !x.h.snapshot().outputs[1].audio_settled,
        "the fade is in flight"
    );
    assert!(
        heard(&adapter).contains("bars"),
        "the outgoing source is heard while the fade lands"
    );
    let (outcome, next) = x.until(t + 1, "return", 60);
    assert_eq!(outcome.outcome, TakeResult::Applied);
    x.run(next, 12);
    assert!(heard(&adapter).is_empty(), "program adds no direct source");
}

#[test]
fn discrete_track_owner_is_published_only_after_the_fade_settles() {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let t = x.run(0, 12);
    x.h.try_take(audio_only(
        "track",
        1,
        AudioChoice::Track {
            name: "eng".into(),
            input: "bars".into(),
        },
    ))
    .unwrap();
    x.tick(t);
    assert_eq!(x.h.snapshot().outputs[1].settled_track_input, None);
    let (outcome, t) = x.until(t + 1, "track", 60);
    assert_eq!(outcome.outcome, TakeResult::Applied);
    let t = x.run(t, 6);
    let snapshot = x.h.snapshot();
    assert_eq!(snapshot.outputs[1].audio, "track:eng");
    assert_eq!(
        snapshot.outputs[1].settled_track_input.as_deref(),
        Some("bars")
    );
    x.h.try_take(audio_only("mix", 1, AudioChoice::Program))
        .unwrap();
    x.tick(t);
    assert_eq!(x.h.snapshot().outputs[1].settled_track_input, None);
}

/// An audio take on a run without program audio, or with neither video nor
/// audio, is refused `Unroutable`; an audio take that changes nothing
/// applies at once.
#[test]
fn audio_takes_without_a_program_audio_slot_are_unroutable() {
    let (mut rt, handle, _) = router(
        2,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let outcomes = handle.outcomes().unwrap();
    let mut disp = dispatcher(2);
    handle
        .try_take(audio_only("a", 1, AudioChoice::Program))
        .unwrap();
    handle
        .try_take(OutputTake {
            operation_id: "none".to_owned(),
            output_index: 1,
            bus: None,
            audio: None,
            principal: "p".to_owned(),
        })
        .unwrap();
    rt.on_tick(0, MediaTime::from_nanos(0), &mut disp, &mut NoDelivery)
        .unwrap();
    let got: Vec<_> = outcomes.try_iter().map(|o| o.outcome).collect();
    assert_eq!(
        got,
        vec![
            TakeResult::Refused(RefuseReason::Unroutable),
            TakeResult::Refused(RefuseReason::Unroutable)
        ]
    );
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let t = x.run(0, 3);
    x.h.try_take(audio_only("same", 1, AudioChoice::Program))
        .unwrap();
    let (o, next) = x.until(t, "same", 2);
    assert_eq!((o.outcome, o.tick), (TakeResult::Applied, next - 1));
    assert_eq!(x.h.snapshot().audio.opened, 0);
}

/// Spec B (flood bound): a change taken while a fade runs never overlaps it
/// and never steps. It starts from the running fade's target at the first
/// grid boundary after that fade ends; the PCM stays continuous.
#[test]
fn a_take_during_a_running_fade_is_queued_after_it() {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let mut t = x.run(0, 12);
    x.h.try_take(audio_only("first", 1, bars_src())).unwrap();
    // Tick until the first fade has started being fed.
    let mut first = None;
    for _ in 0..60 {
        x.tick(t);
        t += 1;
        if let Some(f) = x.tap.lock().unwrap().fades.iter().find(|f| f.0 == 1) {
            first = Some((f.1, f.2));
        }
        if first.is_some() {
            break;
        }
    }
    let (g1, len1) = first.expect("the first fade started");
    assert!(
        x.clock.total_at(t) < g1 + len1,
        "the first fade is still running when the next take drains"
    );
    x.h.try_take(audio_only("second", 1, AudioChoice::Silence))
        .unwrap();
    let (o, t) = x.until(t, "second", 60);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    let first_outcome = x.others.iter().find(|o| o.operation_id == "first");
    assert_eq!(
        first_outcome.map(|o| o.outcome),
        Some(TakeResult::Superseded),
        "latest wins: the first take reports superseded"
    );
    let _ = x.run(t, 4);
    let fades: Vec<(u64, u64)> = x
        .tap
        .lock()
        .unwrap()
        .fades
        .iter()
        .filter(|f| f.0 == 1)
        .map(|f| (f.1, f.2))
        .collect();
    assert_eq!(fades.len(), 2, "{fades:?}");
    let (g2, _) = fades[1];
    assert_eq!(fades[0], (g1, len1), "the running fade ran to its end");
    // The tick block in which the running fade ends is already mixed when
    // it ends: the next fade starts at the first grid boundary at or after
    // that block's end (never inside the running fade, never a step).
    let mut k = 0;
    while x.clock.total_at(k + 1) < g1 + len1 {
        k += 1;
    }
    assert_eq!(
        g2,
        grid_ceil(x.clock.total_at(k + 1), AAC_FRAME_SAMPLES),
        "the next fade starts at the first grid boundary after the running one ends"
    );
    assert!(g2 >= g1 + len1, "no overlap");
    let pcm = x.private_left(1);
    // Between the fades the bus carries the first fade's target exactly.
    for n in g1 + len1..g2 {
        assert!(
            (pcm[&n] - bars(n)).abs() < 1e-6,
            "tone between fades at {n}"
        );
    }
    // No step anywhere above the fade-bounded maximum.
    let worst = (g1 - 1..g2 + 2000)
        .map(|n| (pcm[&(n + 1)] - pcm[&n]).abs())
        .fold(0.0_f32, f32::max);
    let steady = 0.5 * std::f32::consts::TAU * 1_000.0 / 48_000.0;
    assert!(
        worst <= steady * 1.5,
        "largest step {worst} (steady tone {steady})"
    );
}

// ---------------------------------------------------------------------------
// #330 (PR 319 review): router faults.
// ---------------------------------------------------------------------------

/// #330 item 1: a take superseded while its open is wedged releases the
/// open's encoder session at the open's deadline (it leaked forever).
#[test]
fn a_superseded_wedged_open_releases_its_session_at_the_deadline() {
    let (_hold, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let open: OpenFn = Box::new(move |_| {
        let _ = wait.lock().unwrap().recv(); // wedged while the test runs
        Err(OpenError::Failed("unreachable".to_owned()))
    });
    let mut x = harness(2, 6, Some(open));
    x.tick(0);
    x.h.try_take(take("a", 1, src())).unwrap();
    x.tick(1);
    x.tick(2);
    assert_eq!(x.h.snapshot().opens_in_flight, 1, "the open is in flight");
    // Superseded by a take back to Program (no waiter remains).
    x.h.try_take(take("b", 1, PictureBus::Program)).unwrap();
    for t in 3..=OPEN_DEADLINE_TICKS + 3 {
        x.tick(t);
    }
    let got: Vec<_> = x
        .outcomes
        .try_iter()
        .map(|o| (o.operation_id, o.outcome))
        .collect();
    assert!(
        got.contains(&("a".to_owned(), TakeResult::Superseded)),
        "{got:?}"
    );
    assert_eq!(
        x.h.snapshot().opens_in_flight,
        0,
        "the superseded open's session is released at its deadline"
    );
}

/// #330 item 2: two outputs' takes to the same bus with the same settings,
/// while the first open is still in flight, open ONE encoder (+0 for the
/// second), never two.
#[test]
fn two_in_flight_takes_to_one_bus_open_one_encoder() {
    let opens = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&opens);
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        count.fetch_add(1, Ordering::Relaxed);
        // Slow enough that the second take is admitted meanwhile.
        std::thread::sleep(std::time::Duration::from_millis(30));
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = harness(3, 6, Some(open));
    x.tick(0);
    x.h.try_take(take("a", 1, src())).unwrap();
    x.h.try_take(take("b", 2, src())).unwrap();
    let mut got = Vec::new();
    for t in 1..60 {
        x.tick(t);
        got.extend(x.outcomes.try_iter().map(|o| (o.operation_id, o.outcome)));
        if got.len() == 2 {
            break;
        }
    }
    assert!(
        got.contains(&("a".to_owned(), TakeResult::Applied)),
        "{got:?}"
    );
    assert!(
        got.contains(&("b".to_owned(), TakeResult::Applied)),
        "{got:?}"
    );
    assert_eq!(
        opens.load(Ordering::Relaxed),
        1,
        "one encoder for one (bus, settings)"
    );
    assert_eq!(x.h.snapshot().dynamic_encoders_live, 1);
}

/// A fake live encoder whose keyframes can be withheld (its windows then
/// never pass the move gate, so a move onto it stays pending).
struct GatedEnc {
    forced: bool,
    no_keys: Arc<AtomicBool>,
}

impl VideoEncodeWorker for GatedEnc {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        let key = std::mem::take(&mut self.forced) && !self.no_keys.load(Ordering::Acquire);
        Ok(vec![pkt(item.tick, key)])
    }
    fn reorder_bound(&self) -> ReorderBound {
        ReorderBound::NoReorder
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        Ok(Vec::new())
    }
    fn force_keyframe(&mut self) {
        self.forced = true;
    }
}

impl LiveEncoder for GatedEnc {
    fn start_at(&mut self, _t0: u64) {
        self.forced = true;
    }
    fn time_base(&self) -> Rational {
        Rational::new(1, 5)
    }
    fn move_gate(&self) -> MoveGate {
        Box::new(|p| p.is_keyframe() && p.len() == 77)
    }
}

/// Output 1 on a live `cam` key (principal `p`), output 2 on a live `cam2`
/// key (principal `q`), then `cam2`'s keyframes withheld and output 1's take
/// "c" to `cam2` left pending in `Moving(kB)`. Returns (harness, kA, kB,
/// next tick, keyframe switch).
fn stuck_move_onto_a_shared_key() -> (Harness, usize, usize, u64, Arc<AtomicBool>) {
    let no_keys = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&no_keys);
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(GatedEnc {
            forced: false,
            no_keys: Arc::clone(&flag),
        });
        Ok(enc)
    });
    let mut x = harness(3, 6, Some(open));
    x.tick(0);
    let until_applied = |x: &mut Harness, from: u64, op: &str| -> u64 {
        for t in from..from + OPEN_DEADLINE_TICKS {
            x.tick(t);
            let got: Vec<_> = x.outcomes.try_iter().collect();
            if got
                .iter()
                .any(|o| o.operation_id == op && o.outcome == TakeResult::Applied)
            {
                return t + 1;
            }
            assert!(got.is_empty(), "unexpected outcomes {got:?}");
        }
        panic!("{op} never applied");
    };
    x.h.try_take(take("a", 1, src())).unwrap();
    let t = until_applied(&mut x, 1, "a");
    let mut b = take("b", 2, PictureBus::Source("cam2".to_owned()));
    b.principal = "q".to_owned();
    x.h.try_take(b).unwrap();
    let t = until_applied(&mut x, t, "b");
    let ka = x.d.binding_video_key(1).unwrap();
    let kb = x.d.binding_video_key(2).unwrap();
    assert!(ka != 0 && kb != 0 && ka != kb, "two live keys: {ka} {kb}");
    no_keys.store(true, Ordering::Release);
    x.h.try_take(take("c", 1, PictureBus::Source("cam2".to_owned())))
        .unwrap();
    x.tick(t);
    assert!(x.results().is_empty(), "c is pending");
    assert!(
        x.h.snapshot().outputs[1].pending.is_some(),
        "c moves onto the warm key at once"
    );
    assert_eq!(x.d.pending_video_move(1), Some(kb), "the move is pending");
    (x, ka, kb, t + 1, no_keys)
}

/// #330 item 3: an aux failure that rebinds an output to Program while its
/// take's dispatcher move is pending settles that take (it stranded in
/// `Moving` forever, holding its destination key subscribed), and the
/// destination key then lingers and closes like any 0-subscriber key.
#[test]
fn an_aux_fallback_settles_a_take_whose_move_is_pending() {
    let (mut x, _ka, kb, mut t, _no_keys) = stuck_move_onto_a_shared_key();
    x.failed.store(true, Ordering::Release);
    let fell_at = t;
    let mut got = Vec::new();
    for _ in 0..20 {
        x.tick(t);
        t += 1;
        got.extend(
            x.outcomes
                .try_iter()
                .filter(|o| o.output_index == 1)
                .map(|o| (o.operation_id, o.outcome, o.tick)),
        );
    }
    // Settled at the fallback itself, before it is reported (not later by
    // the dispatcher's Superseded echo).
    assert_eq!(
        got,
        vec![
            ("c".to_owned(), TakeResult::Superseded, fell_at),
            (
                String::new(),
                TakeResult::Fallback(FallbackReason::AuxFailed),
                fell_at
            ),
        ],
        "the pending take gets a terminal outcome at the fallback"
    );
    assert!(
        x.h.snapshot().outputs.iter().all(|o| o.pending.is_none()),
        "no take stays pending"
    );
    assert_eq!(x.d.binding_video_key(1), Some(0), "output 1 on Program");
    assert_eq!(x.d.binding_video_key(2), Some(0), "output 2 on Program");
    // kB has no subscriber since the fallback: it lingers, then closes.
    while t < fell_at + LINGER_TICKS - 2 {
        x.tick(t);
        t += 1;
    }
    assert!(!x.d.is_key_failed(kb), "kB lingers");
    for _ in 0..5 {
        x.tick(t);
        t += 1;
    }
    assert!(x.d.is_key_failed(kb), "kB closed after the linger");
}

/// #330 item 3, the dispatcher-Fallback arm: the output's live key fails
/// while its take's move onto another key is pending. The take is settled
/// at the fallback (Superseded) and its move cancelled: it never lands
/// later behind the reported Fallback.
#[test]
fn an_encoder_fallback_settles_a_take_whose_move_is_pending() {
    let (mut x, ka, _kb, mut t, no_keys) = stuck_move_onto_a_shared_key();
    x.r.close(ka, &mut x.d);
    x.tick(t);
    t += 1;
    let got: Vec<_> = x
        .outcomes
        .try_iter()
        .map(|o| (o.operation_id, o.outcome))
        .collect();
    assert!(
        got.contains(&("c".to_owned(), TakeResult::Superseded)),
        "{got:?}"
    );
    assert!(
        got.contains(&(
            String::new(),
            TakeResult::Fallback(FallbackReason::EncoderFailed)
        )),
        "{got:?}"
    );
    assert!(x.h.snapshot().outputs[1].pending.is_none());
    assert_eq!(x.d.pending_video_move(1), None, "the move is cancelled");
    // kB's keyframes return: nothing lands on output 1.
    no_keys.store(false, Ordering::Release);
    for _ in 0..15 {
        x.tick(t);
        t += 1;
    }
    assert_eq!(
        x.d.binding_video_key(1),
        Some(0),
        "output 1 stays on Program"
    );
    let o = &x.h.snapshot().outputs[1];
    assert_eq!((o.bus.as_str(), o.key.as_str()), ("program", "program/0"));
}

/// #330 item 4: a take superseded while the output's current key is
/// already retired (its Fallback not yet drained) cannot cancel the old
/// move by re-asserting that key. The old move is cancelled directly
/// (counted) and never lands later with no take, and the output's `key` and
/// `bus` always agree.
#[test]
fn a_failed_cancel_never_lets_an_old_move_land() {
    let (mut x, ka, kb, mut t, no_keys) = stuck_move_onto_a_shared_key();
    // kA retires between drains (the router has not seen it yet); a take
    // that stays priming supersedes "c".
    x.d.retire_video_key(ka).unwrap();
    x.h.try_take(take("d", 1, PictureBus::Source("nope".to_owned())))
        .unwrap();
    x.tick(t);
    t += 1;
    let got: Vec<_> = x
        .outcomes
        .try_iter()
        .map(|o| (o.operation_id, o.outcome))
        .collect();
    assert!(
        got.contains(&("c".to_owned(), TakeResult::Superseded)),
        "{got:?}"
    );
    assert_eq!(x.h.snapshot().move_cancel_failures, 1, "counted");
    assert_eq!(x.d.pending_video_move(1), None, "the old move is gone");
    // kB's keyframes return while "d" still primes: the old move to kB
    // must not land.
    no_keys.store(false, Ordering::Release);
    for _ in 0..15 {
        x.tick(t);
        t += 1;
        let o = &x.h.snapshot().outputs[1];
        assert_eq!(
            o.key,
            format!("{}/{}", o.bus, x.d.binding_video_key(1).unwrap()),
            "key and bus agree"
        );
    }
    assert_ne!(
        x.d.binding_video_key(1),
        Some(kb),
        "the old move never lands"
    );
    assert_eq!(x.d.binding_video_key(1), Some(0));
}

/// I1: a live encoder that blocks forever in `encode` (never drains its
/// input queue, `WORKER_QUEUE_TICKS` = 4): once its bounded queue fills, the
/// consumer's `offer` is rejected (`Overloaded`), never waited on. A dropped
/// offer counts as a held tick for that key's bus, so Clean — published
/// fresh by the bake consumer every tick, which would otherwise always look
/// "fresh" — degrades and falls back exactly like a lagging aux bus.
struct BlockedEnc {
    forced: bool,
    block: Arc<AtomicBool>,
    gate: Mutex<Receiver<()>>,
    /// The production encoder's contract (`encode_frame_at`): after
    /// `start_at(t0)` it accepts only its next tick, and any other tick is an
    /// error that ends the worker. Enforced here so gap-fill is tested against it.
    next: Option<u64>,
}

impl VideoEncodeWorker for BlockedEnc {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        // Block while `block` is set, polling it so a later `store(false,
        // ..)` lets this call return (used by the transient-stall test);
        // never releases on its own otherwise, so the input queue never
        // drains while `block` stays set.
        let gate = self.gate.lock().unwrap();
        while self.block.load(Ordering::SeqCst) {
            let _ = gate.recv_timeout(std::time::Duration::from_millis(5));
        }
        drop(gate);
        if let Some(next) = self.next {
            if item.tick != next {
                return Err(PipelineError::Output {
                    kind: "encode",
                    reason: format!(
                        "video tick discontinuity: expected {next}, got {}",
                        item.tick
                    ),
                });
            }
        }
        self.next = Some(item.tick + 1);
        let key = std::mem::take(&mut self.forced);
        Ok(vec![pkt(item.tick, key)])
    }
    fn reorder_bound(&self) -> ReorderBound {
        ReorderBound::NoReorder
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        Ok(Vec::new())
    }
    fn force_keyframe(&mut self) {
        self.forced = true;
    }
}

impl LiveEncoder for BlockedEnc {
    fn start_at(&mut self, t0: u64) {
        self.forced = true;
        self.next = Some(t0);
    }
    fn time_base(&self) -> Rational {
        Rational::new(1, 5)
    }
    fn move_gate(&self) -> MoveGate {
        Box::new(|p| p.is_keyframe() && p.len() == 77)
    }
}

/// Build a harness whose live-opened encoder blocks forever in `encode` once
/// `block` is set (never draining its input queue, so `worker.offer` starts
/// returning `Overloaded` once the bounded queue fills). The returned sender
/// keeps the worker's gate open; drop it at the end of the test to let the
/// blocked worker thread return (never leaking a spinning/blocked thread).
fn blocked_harness(outputs: usize) -> (Harness, Arc<AtomicBool>, SyncSender<()>) {
    let block = Arc::new(AtomicBool::new(false));
    let b = Arc::clone(&block);
    let (release, gate) = mpsc::sync_channel::<()>(0);
    let mut gate = Some(gate);
    let open: OpenFn = Box::new(move |_| {
        let e: Box<dyn LiveEncoder> = Box::new(BlockedEnc {
            forced: false,
            block: Arc::clone(&b),
            gate: Mutex::new(gate.take().expect("opened once")),
            next: None,
        });
        Ok(e)
    });
    (harness_with(outputs, 6, Some(open), true), block, release)
}

/// (a): a Clean output whose live encoder worker is blocked never drains its
/// input queue -> `degraded` in the snapshot after ~60 held ticks, then
/// `Fallback(...)` back to Program by ~150. Output 0 (Program) stays
/// contiguous and on time throughout; every `on_tick` call stays well under
/// the real-time envelope (never waits on the blocked encoder).
#[test]
fn a_blocked_clean_encoder_degrades_then_falls_back_and_program_is_unaffected() {
    let (mut x, block, release) = blocked_harness(2);
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    let (_, now) = apply(&mut x, 5, "c");
    assert_eq!(x.d.binding_video_key(1), Some(1), "on the Clean key");
    // Let a few healthy ticks pass before wedging the encoder, so "held"
    // below counts cleanly from the wedge point.
    let mut t = now;
    for _ in 0..3 {
        x.tick(t);
        t += 1;
    }
    // The worker is wedged on purpose from here: never wait on it (#461).
    x.settle = std::time::Duration::ZERO;
    block.store(true, Ordering::SeqCst);
    let wedged_at = t;
    let mut degraded_at = None;
    let mut fell_back_at = None;
    // The pre-existing wedged-worker rule (`WEDGED_ENCODER_TICKS` = 90, a
    // worker producing no events at all) may close the key before the new
    // 150-tick held-bus rule even gets a chance to: either path is a
    // legitimate Fallback, so this loop accepts the first of either and
    // only pins the NEW behaviour this task adds (`degraded` raised from a
    // dropped offer, which did not happen before this change).
    for _ in 0..FALLBACK_AFTER_TICKS + 20 {
        let started = Instant::now();
        x.tick(t);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "on_tick never waits on the blocked encoder: took {:?}",
            started.elapsed()
        );
        if degraded_at.is_none() && x.h.snapshot().outputs[1].degraded {
            degraded_at = Some(t);
        }
        if matches!(
            x.results()
                .iter()
                .find(|r| matches!(r, TakeResult::Fallback(_))),
            Some(TakeResult::Fallback(_))
        ) {
            fell_back_at = Some(t);
            break;
        }
        t += 1;
    }
    // Margin: the worker's own bounded queue (`WORKER_QUEUE_TICKS`) must
    // first fill with real offers before any one is actually dropped (an
    // in-flight recv on the worker thread can also absorb one more), so the
    // "held" count only starts climbing a few ticks after the wedge; the
    // design doc states the bounds as "~60"/"~150" for exactly this reason.
    let sched_margin: u64 = 20;
    let degraded_at = degraded_at.expect("Clean degrades once its queue is saturated");
    let fell_back_at = fell_back_at.expect("Clean falls back to Program");
    assert!(
        degraded_at - wedged_at < DEGRADED_AFTER_TICKS + sched_margin,
        "degraded close to the 60-held-tick bound: {} ticks after the wedge",
        degraded_at - wedged_at + 1
    );
    assert!(
        fell_back_at - wedged_at < FALLBACK_AFTER_TICKS + sched_margin,
        "fallback close to the 150-held-tick bound: {} ticks after the wedge",
        fell_back_at - wedged_at + 1
    );
    assert_eq!(x.d.binding_video_key(1), Some(0), "back on Program");
    let o0: Vec<i64> = x
        .windows_of(0)
        .iter()
        .filter_map(|w| w.first().map(|p| p.0))
        .collect();
    assert!(
        o0.windows(2).all(|w| w[1] == w[0] + 1),
        "Program windows contiguous and on time throughout: {o0:?}"
    );
    assert_eq!(
        o0.len(),
        usize::try_from(t).unwrap(),
        "Program delivered exactly one window per tick"
    );
    drop(release);
}

/// (b): same scenario, on a source bus (not Clean): a live encoder whose
/// queue fills with dropped offers degrades and falls back just like Clean.
#[test]
fn a_blocked_source_encoder_degrades_then_falls_back() {
    let (mut x, block, release) = blocked_harness(2);
    x.tick(0);
    x.h.try_take(take("a", 1, src())).unwrap();
    let (_, now) = apply(&mut x, 1, "a");
    assert_eq!(x.d.binding_video_key(1), Some(1));
    let mut t = now;
    for _ in 0..3 {
        x.tick(t);
        t += 1;
    }
    // The worker is wedged on purpose from here: never wait on it (#461).
    x.settle = std::time::Duration::ZERO;
    block.store(true, Ordering::SeqCst);
    let wedged_at = t;
    let mut degraded_at = None;
    let mut fell_back_at = None;
    // As in the Clean test: the pre-existing wedged-worker rule (90 ticks of
    // total silence) may close the key before the new 150-tick held-bus
    // rule gets a chance to; either is a legitimate Fallback here.
    for _ in 0..FALLBACK_AFTER_TICKS + 20 {
        x.tick(t);
        if degraded_at.is_none() && x.h.snapshot().outputs[1].degraded {
            degraded_at = Some(t);
        }
        if x.results()
            .iter()
            .any(|r| matches!(r, TakeResult::Fallback(_)))
        {
            fell_back_at = Some(t);
            break;
        }
        t += 1;
    }
    // Margin, same reasoning as the Clean test above.
    let sched_margin: u64 = 20;
    let degraded_at = degraded_at.expect("degrades once its queue is saturated");
    let fell_back_at = fell_back_at.expect("falls back to Program");
    assert!(
        degraded_at - wedged_at < DEGRADED_AFTER_TICKS + sched_margin,
        "degraded close to the 60-held-tick bound"
    );
    assert!(
        fell_back_at - wedged_at < FALLBACK_AFTER_TICKS + sched_margin,
        "fallback close to the 150-held-tick bound"
    );
    assert_eq!(x.d.binding_video_key(1), Some(0), "back on Program");
    drop(release);
}

/// (c): a transient stall of fewer than `MAX_GAP_FILL_TICKS` dropped offers
/// must not degrade or fall back: the encoder catches up (unblocks) well
/// inside the gap-fill horizon.
#[test]
fn a_transient_offer_stall_within_the_gap_fill_horizon_never_degrades() {
    let (mut x, block, release) = blocked_harness(2);
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    let (_, now) = apply(&mut x, 5, "c");
    let mut t = now;
    for _ in 0..3 {
        x.tick(t);
        t += 1;
    }
    // The worker is wedged on purpose from here: never wait on it (#461).
    x.settle = std::time::Duration::ZERO;
    block.store(true, Ordering::SeqCst);
    // A short stall (6 ticks, as when this test was written against the old
    // 8-tick gap-fill bound): well under the degraded bound.
    let stall_ticks: u64 = 6;
    for _ in 0..stall_ticks {
        x.tick(t);
        t += 1;
    }
    block.store(false, Ordering::SeqCst);
    for _ in 0..10 {
        x.tick(t);
        t += 1;
    }
    assert!(
        !x.h.snapshot().outputs[1].degraded,
        "a transient stall under the gap-fill horizon never degrades"
    );
    assert!(
        x.results()
            .iter()
            .all(|r| !matches!(r, TakeResult::Fallback(_))),
        "no fallback from a transient stall"
    );
    assert_eq!(x.d.binding_video_key(1), Some(1), "still on the Clean key");
    drop(release);
}

/// #329: a refused boot take is re-issued no sooner than the retry period;
/// an operator take on the same output ends the boot intent for good (the
/// boot take is superseded and never re-issued).
#[test]
fn an_operator_take_ends_a_boot_take_retry_window() {
    let (mut r, h, _aux) = router(
        2,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let outcomes = h.outcomes().unwrap();
    let mut d = dispatcher(2);
    let boot = OutputTake {
        operation_id: format!("{BOOT_TAKE_PREFIX}o1"),
        output_index: 1,
        bus: Some(PictureBus::Source("cam".to_owned())),
        audio: None,
        principal: BOOT_PRINCIPAL.to_owned(),
    };
    h.try_take(boot).unwrap();
    // CADENCE is 5/1: 2 s = 10 ticks; the prime deadline is 50 ticks.
    let mut t = 0;
    let mut refused = Vec::new();
    while refused.len() < 2 {
        r.on_tick(t, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
            .unwrap();
        refused.extend(outcomes.try_iter().map(|o| (o.tick, o.outcome)));
        t += 1;
        assert!(t < 400, "never retried: {refused:?}");
    }
    assert!(refused
        .iter()
        .all(|(_, o)| *o == TakeResult::Refused(RefuseReason::FeedNotFresh)));
    assert!(refused[1].0 - refused[0].0 >= TAKE_PRIME_DEADLINE_TICKS);
    assert_eq!(r.snapshot.load().boot_takes_pending, 1);
    // The operator takes Program on that output while the boot take retries.
    h.try_take(take("op", 1, PictureBus::Program)).unwrap();
    for _ in 0..200 {
        r.on_tick(t, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
            .unwrap();
        t += 1;
    }
    let after: Vec<_> = outcomes
        .try_iter()
        .map(|o| (o.operation_id, o.outcome))
        .collect();
    // At most one boot outcome (the pending attempt, superseded) and then
    // only the operator's take.
    let boot: Vec<_> = after
        .iter()
        .filter(|(op, _)| op.starts_with(BOOT_TAKE_PREFIX))
        .collect();
    assert!(
        boot.len() <= 1 && boot.iter().all(|(_, o)| *o == TakeResult::Superseded),
        "the boot take is never re-issued after an operator take: {after:?}"
    );
    assert!(
        after
            .iter()
            .any(|(op, o)| op == "op" && *o == TakeResult::Applied),
        "{after:?}"
    );
    assert_eq!(r.snapshot.load().boot_takes_pending, 0);
}

/// R2-1 (media lens): a bake-consumer stall sheds hot-queue ticks from the
/// Clean bus exactly like Program's own base-worker substitution loop.
/// Scenario: a genuine consumer gap of `k = 8` missed ticks (never
/// published/ticked at all, simulating what the pipeline's
/// `missing_ticks_before` computes when the hot queue sheds them),
/// substituted via `substitute_clean` before the surviving tick's own
/// `publish_clean`/`on_tick`. Observed directly at the Clean live encoder
/// (`PtrEnc`, which records every tick `encode()` actually received, i.e.
/// strictly AFTER `GapFill` has already tried to paper over any gap):
/// without `substitute_clean`, the Clean worker would be offered only the
/// surviving tick 8+ ticks after its last offer — a gap beyond `GapFill`'s
/// own `MAX_GAP_FILL_TICKS` bound — and `GapFill::encode` would return an
/// error (`tick gap ...`), ending the worker thread and failing the key
/// (`Fallback`). The fix makes the Clean worker see every tick strictly
/// consecutively (the substituted ticks, then the surviving tick) and the key
/// survives. The test pins that substitution itself delivers the gap (the
/// first four substituted ticks reach the encoder before anything new is
/// published); on a loaded host the tail of a long substitution can be
/// dropped by the bounded queue and is closed by `GapFill` at the next
/// accepted offer (one extra tick at most), as `substitute_clean` documents.
#[test]
fn a_consumer_gap_on_clean_is_substituted_like_program_and_never_fails_the_key() {
    let (mut x, seen) = ptr_harness(2);
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    let (_, now) = apply(&mut x, 5, "c");
    let mut t = now;
    for _ in 0..3 {
        x.tick(t);
        t += 1;
    }
    let last_fed_tick = t;
    // Bounded waits that publish NOTHING: only the worker thread advances.
    let wait_for_encoded = |tick: u64| {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while Instant::now() < deadline && !seen.lock().unwrap().iter().any(|(s, _)| *s >= tick) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    };
    // The worker has drained every pre-gap tick, so its bounded queue
    // (`WORKER_QUEUE_TICKS` = 4) is empty when the gap is substituted.
    wait_for_encoded(last_fed_tick - 1);
    // The genuine consumer gap: `FRAME_SUBSTITUTION_LIMIT` in `pipeline.rs`
    // is 8, matching `MAX_GAP_FILL_TICKS` — exactly the boundary where an
    // unfilled gap handed straight to the Clean worker (no
    // `substitute_clean`) would fail it outright, since `GapFill::encode`
    // checks `item.tick - next > MAX_GAP_FILL_TICKS` BEFORE filling anything
    // in, and 8 is already over that strict `>` bound once GapFill's own
    // `next` is one past `last_fed_tick`.
    let gap: u64 = 8;
    let surviving_tick = last_fed_tick + gap + 1;
    x.tick_after_clean_gap(last_fed_tick + 1, surviving_tick);
    // Substitution, not the GapFill backstop: with the queue empty, the
    // first four substituted ticks are accepted whatever the scheduling, and
    // they reach the encoder before any later tick is published.
    let first_four = last_fed_tick + 4;
    wait_for_encoded(first_four);
    {
        let got: Vec<u64> = seen.lock().unwrap().iter().map(|(s, _)| *s).collect();
        assert!(
            (last_fed_tick + 1..=first_four).all(|s| got.contains(&s)),
            "the substituted ticks reached the encoder before any new frame: {got:?}"
        );
    }
    // On a loaded runner the worker may not keep up with the rest of the
    // substitution: `substitute_clean` stops at the first refused offer, and
    // the surviving tick's own offer can be dropped (never blocked). The
    // key's `GapFill` then closes the rest at the next accepted offer, by
    // design (its bound covers a full substitution gap plus a full queue).
    // At most ONE further tick is published for that backstop.
    wait_for_encoded(surviving_tick);
    if !seen
        .lock()
        .unwrap()
        .iter()
        .any(|(s, _)| *s == surviving_tick)
    {
        x.tick(surviving_tick + 1);
        wait_for_encoded(surviving_tick + 1);
    }
    assert!(
        x.results()
            .iter()
            .all(|r| !matches!(r, TakeResult::Fallback(_))),
        "the Clean key must not fail from a substituted consumer gap: {:?}",
        x.results()
    );
    assert!(
        !x.d.is_key_failed(1),
        "the Clean key's encoder must not have ended from an unfilled gap"
    );
    let ticks: Vec<u64> = seen.lock().unwrap().iter().map(|(t, _)| *t).collect();
    assert!(
        ticks.contains(&surviving_tick),
        "the surviving tick reached the Clean encoder: {ticks:?}"
    );
    assert!(
        ticks.windows(2).all(|w| w[1] == w[0] + 1),
        "the Clean encoder's observed tick sequence is strictly consecutive \
         with no gap, proving the substituted ticks closed it: {ticks:?}"
    );
    assert!(
        ticks
            .iter()
            .min()
            .is_some_and(|&first| first <= last_fed_tick),
        "the sequence covers back through the last healthy tick: {ticks:?}"
    );
}

/// PR #326 round 3 (invariants + abuse lenses): starvation is counted per
/// KEY. A second, healthy key on the same picture bus (another output with
/// other encoder settings) accepts its offers every tick; that must not hide
/// the starved key the output rides: the output is marked degraded at about
/// `DEGRADED_AFTER_TICKS` refused offers, before any fallback.
#[test]
fn a_healthy_sibling_key_never_hides_a_starved_key_on_the_same_bus() {
    let (mut x, block, release) = blocked_harness(2);
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    let (_, now) = apply(&mut x, 5, "c");
    assert_eq!(x.d.binding_video_key(1), Some(1), "on the Clean key");
    // A healthy sibling on Clean (as a second output with other settings).
    let live = Arc::new(AtomicUsize::new(0));
    let sibling = inject(
        &mut x.r,
        &mut x.d,
        PictureBus::Clean,
        Counted::boxed(&live, 0),
    );
    let mut t = now;
    for _ in 0..3 {
        x.tick(t);
        t += 1;
    }
    // The worker is wedged on purpose from here: never wait on it (#461).
    x.settle = std::time::Duration::ZERO;
    block.store(true, Ordering::SeqCst);
    let wedged_at = t;
    let mut degraded_at = None;
    for _ in 0..FALLBACK_AFTER_TICKS + 20 {
        x.tick(t);
        let fell_back = x
            .results()
            .iter()
            .any(|r| matches!(r, TakeResult::Fallback(_)));
        if x.h.snapshot().outputs[1].degraded {
            degraded_at = Some(t);
            break;
        }
        assert!(
            !fell_back,
            "the starved key fell back before it was ever reported degraded"
        );
        t += 1;
    }
    let degraded_at = degraded_at.expect("the starved key's output is marked degraded");
    assert!(
        degraded_at - wedged_at < DEGRADED_AFTER_TICKS + 20,
        "degraded near the 60-refused-offer bound: {} ticks after the wedge",
        degraded_at - wedged_at
    );
    assert!(
        x.r.dynamic.iter().any(|d| d.key == sibling),
        "the healthy sibling key is untouched"
    );
    drop(release);
}

/// PR #326 round 3: a consumer gap while the Clean worker's queue is already
/// full. Substitution offers are refused; the refused ticks must stay a gap
/// the key's own `GapFill` closes once the encoder drains, never a jump that
/// fails the key.
#[test]
fn a_consumer_gap_on_a_full_clean_queue_never_fails_the_key() {
    let (mut x, block, release) = blocked_harness(2);
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    let (_, now) = apply(&mut x, 5, "c");
    let mut t = now;
    for _ in 0..3 {
        x.tick(t);
        t += 1;
    }
    // Fill the worker's queue (and its in-flight slot).
    // The worker is wedged on purpose from here: never wait on it (#461).
    x.settle = std::time::Duration::ZERO;
    block.store(true, Ordering::SeqCst);
    for _ in 0..6 {
        x.tick(t);
        t += 1;
    }
    // A full consumer gap of 8 ticks while the queue is full.
    let surviving = t + 8;
    x.tick_after_clean_gap(t, surviving);
    t = surviving + 1;
    block.store(false, Ordering::SeqCst);
    for _ in 0..20 {
        x.tick(t);
        t += 1;
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    let results = x.results();
    assert!(
        results
            .iter()
            .all(|r| !matches!(r, TakeResult::Fallback(_))),
        "the Clean key survives the gap: {results:?}"
    );
    assert!(!x.d.is_key_failed(1), "the Clean key's worker did not end");
    assert_eq!(x.d.binding_video_key(1), Some(1), "still on the Clean key");
    drop(release);
}

/// PR #326 round 4: a key that refuses every substitution offer but accepts
/// every surviving tick is still starved: the accepted survivor after a
/// refused substitution never resets the count, so repeated consumer gaps
/// reach the degraded bound.
#[test]
fn refused_substitutions_count_toward_starvation_across_accepted_survivors() {
    let (mut x, seen) = ptr_harness(2);
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    let (_, now) = apply(&mut x, 5, "c");
    x.tick(now);
    let key = x.d.binding_video_key(1).unwrap();
    // Model "refuse the substitution, accept the survivor" directly on the
    // key's bookkeeping: each round, a substitution offer is refused.
    for round in 0..=DEGRADED_AFTER_TICKS {
        if let Some(d) = x.r.dynamic.iter_mut().find(|d| d.key == key) {
            d.starved = d.starved.saturating_add(1);
            d.refused_this_tick = true;
        }
        x.tick(now + 1 + round);
    }
    let starved = x.r.dynamic.iter().find(|d| d.key == key).map(|d| d.starved);
    assert!(
        starved.is_some_and(|s| s > DEGRADED_AFTER_TICKS),
        "accepted survivors did not reset the refusals: {starved:?}"
    );
    assert!(x.h.snapshot().outputs[1].degraded, "the output is degraded");
    drop(seen);
}

// ---- #342: routed feeds at an output format ----

fn vertical_format() -> crate::routing_aux::AuxFormat {
    crate::routing_aux::AuxFormat::new(
        1080,
        1920,
        multiview_config::OutputFit::new(
            multiview_config::OutputFitMode::Cover,
            multiview_config::Anchor::Center,
        ),
    )
}

fn take_until_applied(x: &mut Harness, ops: &[&str], from: u64) -> u64 {
    let mut applied = 0;
    let mut now = from;
    while now < from + OPEN_DEADLINE_TICKS && applied < ops.len() {
        x.tick(now);
        for o in x.outcomes.try_iter() {
            if o.outcome == TakeResult::Applied && ops.contains(&o.operation_id.as_str()) {
                applied += 1;
            }
        }
        now += 1;
    }
    assert_eq!(applied, ops.len(), "every take applied");
    now
}

#[test]
fn a_cell_edit_fences_queued_and_priming_takes_including_atomic_sets() {
    for removed in [false, true] {
        for grouped in [false, true] {
            for priming in [false, true] {
                let mut x = harness(3, 6, None);
                let bus = PictureBus::Cell(multiview_control::output_routing::CellBinding {
                    revision: next_layout_revision(),
                    address: Arc::new(multiview_config::CellFeed {
                        layout: "show".into(),
                        cell: "left".into(),
                    }),
                    input: "cam".into(),
                });
                if grouped {
                    x.h.try_take_set(take_set("set", "p", &[(1, bus), (2, cam2())], None))
                        .unwrap();
                } else {
                    x.h.try_take(take("single", 1, bus)).unwrap();
                }
                if priming {
                    x.tick(0);
                    assert!(x.r.outputs[1].pending.is_some());
                }
                let PictureBus::Layout(edit) = layout_bus("show") else {
                    panic!("expected a layout fixture")
                };
                let change = if removed {
                    LayoutChange::Removed {
                        id: "show".into(),
                        revision: next_layout_revision(),
                    }
                } else {
                    LayoutChange::Edited(edit)
                };
                x.h.try_layout_change(change).unwrap();
                x.tick(u64::from(priming));
                assert!(x
                    .r
                    .outputs
                    .iter()
                    .all(|o| o.pending.is_none() && o.bus == PictureBus::Program));
                let outcomes = x.results();
                assert_eq!(outcomes.len(), if grouped { 2 } else { 1 });
                assert!(outcomes
                    .iter()
                    .all(|o| *o == TakeResult::Refused(RefuseReason::Unroutable)));
            }
        }
    }
}

#[test]
fn cell_edit_after_clock_commit_refreshes_the_landed_member_without_splitting_the_set() {
    exercise_committed_cell_edit(3);
}

#[test]
fn cell_edit_after_clock_commit_keeps_landed_owner_without_overlap_capacity() {
    exercise_committed_cell_edit(2);
}

fn exercise_committed_cell_edit(cap: usize) {
    let mut x = harness(3, 6, None);
    // The old per-caller count is gone (ADR-0122). `cap == 2` is the
    // no-room case: the open queue is full, so the make-before-break
    // candidate cannot open and the landed picture stays.
    let queue_full = cap < 3;
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready());
    let address = Arc::new(multiview_config::CellFeed {
        layout: "show".into(),
        cell: "left".into(),
    });
    let binding = |input: &str| multiview_control::output_routing::CellBinding {
        address: Arc::clone(&address),
        revision: next_layout_revision(),
        input: input.into(),
    };
    let old = PictureBus::Cell(binding("cam"));
    x.tick(0);
    x.h.try_take_set(take_set(
        "cell-set",
        "p",
        &[(1, old.clone()), (2, src())],
        Some(&arm),
    ))
    .unwrap();
    let mut t = 1;
    loop {
        assert!(t < OPEN_DEADLINE_TICKS);
        x.tick_layouts(t, std::slice::from_ref(&old));
        let committed = clock_composes(&arm, t);
        t += 1;
        if committed {
            break;
        }
    }
    assert_eq!(
        x.h.snapshot().outputs[1]
            .cells
            .pending
            .as_ref()
            .unwrap()
            .input,
        "cam"
    );
    let target = binding("cam2");
    let new = PictureBus::Cell(target.clone());
    if queue_full {
        x.r.fill_open_queue_for_test();
    }
    x.h.try_layout_change(LayoutChange::CellsOnly {
        id: "show".into(),
        revision: target.revision,
        targets: Arc::from([(1, target)]),
    })
    .unwrap();
    let start = t;
    while t < start + OPEN_DEADLINE_TICKS && x.r.outputs[1].bus != new {
        x.tick_layouts(t, &[old.clone(), new.clone()]);
        t += 1;
    }
    let outcomes = x.outcomes.try_iter().collect::<Vec<_>>();
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().all(|o| o.operation_id == "cell-set"
        && o.tick == arm.tick()
        && o.outcome == TakeResult::Applied));
    assert_eq!(x.r.outputs[2].bus, src());
    assert_eq!(x.h.snapshot().set_partial, 0);
    if queue_full {
        assert_eq!(x.r.outputs[1].bus, old);
        assert_eq!(x.r.outputs[1].since, arm.tick());
    } else {
        assert_eq!(x.r.outputs[1].bus, new);
        assert!(x.r.outputs[1].since > arm.tick());
    }
    program_is_contiguous(&x, t - 1);
}

#[test]
fn cell_edit_primes_only_authorized_outputs_and_keeps_old_owner_until_fresh() {
    exercise_cell_refresh(true);
}

#[test]
fn cell_edit_keeps_preplacement_tap_when_whole_wall_cannot_render() {
    exercise_cell_refresh(false);
}

fn exercise_cell_refresh(drawable: bool) {
    let mut x = harness(2, 6, None);
    let address = Arc::new(multiview_config::CellFeed {
        layout: "show".into(),
        cell: "left".into(),
    });
    let old = PictureBus::Cell(multiview_control::output_routing::CellBinding {
        revision: next_layout_revision(),
        address: Arc::clone(&address),
        input: "cam".into(),
    });
    let mut t = 0;
    for i in 0..2 {
        for _ in 0..FORCE_FLOOR_TICKS {
            x.tick_layouts(t, std::slice::from_ref(&old));
            t += 1;
        }
        x.h.try_take(take("patch", i, old.clone())).unwrap();
        let start = t;
        while x.r.outputs[i].bus != old {
            assert!(t < start + OPEN_DEADLINE_TICKS);
            x.tick_layouts(t, std::slice::from_ref(&old));
            t += 1;
        }
    }
    assert_eq!(x.results(), vec![TakeResult::Applied; 2]);
    let PictureBus::Layout(mut edit) = layout_bus("show") else {
        panic!("layout fixture")
    };
    let body = Arc::make_mut(&mut edit.body);
    body.cell_indices.insert("left".into(), 0);
    body.layout.cells[0].source = Some("cam2".into());
    let target = body.cell_binding(&address).unwrap();
    let new = PictureBus::Cell(target.clone());
    let old_key = x.d.binding_video_key(0);
    let change = if drawable {
        LayoutChange::WithCells(edit, Arc::from([(0, target)]))
    } else {
        LayoutChange::CellsOnly {
            id: address.layout.clone(),
            revision: target.revision,
            targets: Arc::from([(0, target)]),
        }
    };
    x.h.try_layout_change(change).unwrap();
    for _ in 0..3 {
        x.tick_layouts(t, std::slice::from_ref(&old));
        t += 1;
        assert_eq!(x.r.outputs[0].bus, old);
        assert_eq!(x.d.binding_video_key(0), old_key);
    }
    assert!(x.r.outputs[0].pending.is_some());
    assert!(x.r.outputs[1].pending.is_none());
    let preparing = x.h.snapshot();
    let owners = &preparing.outputs[0].cells;
    assert_eq!(owners.current.as_ref().unwrap().input, "cam");
    assert_eq!(owners.pending.as_ref().unwrap().input, "cam2");
    let start = t;
    while x.r.outputs[0].bus != new {
        assert!(t < start + OPEN_DEADLINE_TICKS);
        x.tick_layouts(t, &[old.clone(), new.clone()]);
        t += 1;
        assert_eq!(x.r.outputs[1].bus, old);
    }
    assert_ne!(x.d.binding_video_key(0), old_key);
    assert_eq!(x.h.snapshot().outputs[0].bus, address.picture_bus());
    let landed = x.h.snapshot();
    assert_eq!(landed.outputs[0].cells.current, owners.pending);
    assert_eq!(landed.outputs[0].cells.pending, None);
    assert_eq!(landed.outputs[1].cells.current, owners.current);
    assert!(
        x.outcomes.try_recv().is_err(),
        "no synthetic operator outcome"
    );
    // The base worker publishes tick t-1 at t, closing the last window.
    x.tick_layouts(t, &[old, new]);
    program_is_contiguous(&x, t);
}

#[test]
fn a_cell_take_changes_owner_without_changing_its_public_address() {
    let mut x = harness(1, 6, None);
    let mut tick = 0;
    let mut prior = None;
    for input in ["cam", "cam2"] {
        let binding = multiview_control::output_routing::CellBinding {
            revision: next_layout_revision(),
            address: Arc::new(multiview_config::CellFeed {
                layout: "show".into(),
                cell: "left".into(),
            }),
            input: input.into(),
        };
        let bus = PictureBus::Cell(binding.clone());
        x.h.try_take(take(input, 0, bus.clone())).unwrap();
        let start = tick;
        loop {
            assert!(tick < start + OPEN_DEADLINE_TICKS);
            for (active, _) in x.r.feed_keys() {
                if let Some(slot) = x.r.slot(&active) {
                    slot.latest
                        .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                            tick,
                            generation: 1,
                            frame: canvas(),
                        })));
                }
            }
            x.tick(tick);
            tick += 1;
            if let Some(outcome) = x.outcomes.try_iter().find(|o| o.operation_id == input) {
                assert_eq!(outcome.outcome, TakeResult::Applied);
                break;
            }
        }
        assert_eq!(x.h.snapshot().outputs[0].bus, binding.address.picture_bus());
        assert_eq!(x.r.outputs[0].bus, bus);
        let content = x.r.cast_video_content(0).unwrap();
        assert_ne!(prior.as_ref(), Some(&content));
        prior = Some(content);
    }
}

#[test]
fn two_outputs_with_the_same_format_share_one_dynamic_key_and_one_feed() {
    let mut x = harness(2, 6, None);
    x.r.cfg.formats = vec![Some(vertical_format()); 2];
    for t in 0..5 {
        x.tick(t);
    }
    // (Takes landing in the same tick, before the first open completes, may
    // open twice, exactly as for canvas-format outputs; a later take shares.)
    x.h.try_take(take("a", 0, src())).unwrap();
    let mut now = take_until_applied(&mut x, &["a"], 5);
    // Past the key's forced-IDR floor, so the joining take gets its IDR.
    for _ in 0..FORCE_FLOOR_TICKS {
        x.tick(now);
        now += 1;
    }
    x.h.try_take(take("b", 1, src())).unwrap();
    take_until_applied(&mut x, &["b"], now);
    assert_eq!(
        x.r.feed_keys(),
        vec![(src(), Some(vertical_format()))],
        "one feed per (bus, format)"
    );
    let keys = x.r.dynamic_keys();
    assert_eq!(keys.len(), 1, "one dynamic key: {keys:?}");
    assert_eq!(keys[0].1, Some(vertical_format()));
    assert_eq!(x.d.binding_video_key(0), Some(keys[0].3));
    assert_eq!(x.d.binding_video_key(1), Some(keys[0].3));
    assert!(
        x.r.slot(&src()).is_none(),
        "no canvas-format feed is composed for formatted outputs"
    );
}

#[test]
fn two_outputs_with_different_formats_get_two_feeds_and_two_keys() {
    let mut x = harness(2, 6, None);
    x.r.cfg.formats = vec![Some(vertical_format()), None];
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("a", 0, src())).unwrap();
    x.h.try_take(take("b", 1, src())).unwrap();
    take_until_applied(&mut x, &["a", "b"], 5);
    assert_eq!(
        x.r.feed_keys(),
        vec![(src(), None), (src(), Some(vertical_format()))],
        "one feed per format of the same source"
    );
    let keys = x.r.dynamic_keys();
    assert_eq!(
        keys.len(),
        2,
        "one key per (picture, format, settings): {keys:?}"
    );
    assert_ne!(x.d.binding_video_key(0), x.d.binding_video_key(1));
    let formatted = keys.iter().find(|k| k.1.is_some()).unwrap();
    assert_eq!(x.d.binding_video_key(0), Some(formatted.3));
}

#[test]
fn a_formatted_output_falls_back_to_its_own_base_key() {
    let mut x = harness(2, 6, None);
    x.r.cfg.formats = vec![Some(vertical_format()), None];
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("a", 0, src())).unwrap();
    let now = take_until_applied(&mut x, &["a"], 5);
    // The routed feed stops: the lag rule moves the output to its base key.
    x.aux_publishes = false;
    let mut fell = None;
    for t in now..now + FALLBACK_AFTER_TICKS + 20 {
        x.tick(t);
        if x.outcomes
            .try_iter()
            .any(|o| matches!(o.outcome, TakeResult::Fallback(_)))
        {
            fell = Some(t);
            break;
        }
    }
    let fell = fell.expect("a held formatted feed falls back");
    for t in fell + 1..fell + 12 {
        x.tick(t);
    }
    assert_eq!(x.d.binding_video_key(0), Some(x.r.cfg.base_keys[0]));
}

/// #342 review A2: the published live key carries the output format, and the
/// plan counts a take at a different format onto the same source as +1.
#[test]
fn the_plan_counts_a_different_format_as_plus_one() {
    use multiview_control::output_routing::{OutputRouting, RoutedFeed};
    let mut x = harness(2, 6, None);
    x.r.cfg.formats = vec![Some(vertical_format()), None];
    let h = x.h.clone().with_outputs(vec![
        RunOutput {
            id: Some("tall".into()),
            settings: 0,
            feed_format: Some(vertical_format()),
            base_format: None,
            routable: true,
            program_audio: true,
            audio_capability: multiview_config::OutputAudioCapability::new(
                multiview_config::TrackDelivery::None,
                multiview_config::TrackCapacity::AtMost(0),
            ),
            codec_name: String::new(),
        },
        RunOutput {
            id: Some("wide".into()),
            settings: 0,
            feed_format: None,
            base_format: None,
            routable: true,
            program_audio: true,
            audio_capability: multiview_config::OutputAudioCapability::new(
                multiview_config::TrackDelivery::None,
                multiview_config::TrackCapacity::AtMost(0),
            ),
            codec_name: String::new(),
        },
    ]);
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let cam = RoutedFeed::Source("cam".into());
    for t in 0..5 {
        x.tick(t);
    }
    x.h.try_take(take("a", 0, src())).unwrap();
    take_until_applied(&mut x, &["a"], 5);
    let name = crate::routing_aux::feed_name(&src(), Some(vertical_format()));
    assert_eq!(x.h.snapshot().live_keys, vec![(name, 0)]);
    assert!(
        adapter.plan("wide", &cam).unwrap().needs_encoder,
        "same settings index, other format: +1"
    );
    assert!(
        !adapter.plan("tall", &cam).unwrap().needs_encoder,
        "same (bus, format, settings): +0"
    );
}

/// #342 review A2, amended by ADR-0122: distinct formats still open
/// distinct encodes, and the open queue (not a compiled count) bounds how
/// many of those opens are in flight at once. Every take lands, because
/// the queue drains as each open finishes.
#[test]
fn format_keyed_feeds_are_bounded_by_the_encoder_cap() {
    const OUTPUTS: usize = 6;
    let mut x = harness(OUTPUTS, OPEN_QUEUE, None);
    x.r.cfg.formats = (0..OUTPUTS)
        .map(|i| {
            Some(crate::routing_aux::AuxFormat::new(
                64 + 16 * u32::try_from(i).unwrap(),
                64,
                multiview_config::OutputFit::default(),
            ))
        })
        .collect();
    for t in 0..5 {
        x.tick(t);
    }
    for i in 0..OUTPUTS {
        x.h.try_take(take(&i.to_string(), i, src())).unwrap();
    }
    let mut max_in_flight = 0;
    for t in 5..5 + OPEN_DEADLINE_TICKS {
        x.tick(t);
        max_in_flight = max_in_flight.max(x.r.opens.len());
        assert!(
            x.r.opens.len() <= OPEN_QUEUE,
            "opens in flight stay inside the open queue"
        );
    }
    assert!(
        max_in_flight <= OPEN_QUEUE,
        "never more than the open queue in flight: {max_in_flight}"
    );
    // No compiled count refused a take: six distinct formats, six keys.
    assert_eq!(x.r.dynamic_keys().len(), OUTPUTS, "{:?}", x.r.feed_keys());
    assert_eq!(x.r.feed_keys().len(), OUTPUTS);
}

/// #342 B2 (+ review M1/M2/M4): the plan's §12.4 path through the adapter,
/// decided by the aux thread's own pass-through predicate. Program is P1
/// (the base key); Clean is P2 on a canvas-sized base key and P3 on a
/// formatted one; a source or the PVW source whose newest tile passes
/// through at the output's feed format is P2 — a canvas-sized cover output
/// included when the tile is canvas-sized — and any other tile is P3 with one
/// convert; once a (picture, format) key is live a second output at that
/// format is P1.
#[test]
fn plan_slot_reports_the_cheapest_path() {
    use multiview_control::output_routing::{OutputRouting, PlanPath, RoutedFeed};
    let mut x = harness_with(4, 6, None, true);
    // The canvas below is 16x16; harness tiles are 16x16.
    let canvas_cover = crate::routing_aux::AuxFormat::new(
        16,
        16,
        multiview_config::OutputFit::new(
            multiview_config::OutputFitMode::Cover,
            multiview_config::Anchor::Center,
        ),
    );
    x.r.cfg.formats = vec![
        None,
        Some(vertical_format()),
        Some(vertical_format()),
        Some(canvas_cover),
    ];
    let (s1, s2) = (Arc::clone(&x.store), Arc::clone(&x.store2));
    let stores: crate::routing_aux::StoreLookup = Arc::new(move |id: &str| match id {
        "cam" => Some(Arc::clone(&s1)),
        "cam2" => Some(Arc::clone(&s2)),
        _ => None,
    });
    let canvas = crate::routing_aux::AuxCanvas {
        width: 16,
        height: 16,
        color: CanvasColor::default().output_tag(),
    };
    let pvw = Arc::new(SwapCell::new(Some(Arc::<str>::from("cam"))));
    let run = |id: &str, feed_format, base_format| RunOutput {
        id: Some(id.into()),
        settings: 0,
        feed_format,
        base_format,
        routable: true,
        program_audio: true,
        audio_capability: multiview_config::OutputAudioCapability::new(
            multiview_config::TrackDelivery::None,
            multiview_config::TrackCapacity::AtMost(0),
        ),
        codec_name: String::new(),
    };
    let h =
        x.h.clone()
            .with_outputs(vec![
                run("wide", None, None),
                run("tall", Some(vertical_format()), Some(vertical_format())),
                run("tall2", Some(vertical_format()), Some(vertical_format())),
                // Canvas-sized with a cover fit: its base key is the canvas.
                run("cover", Some(canvas_cover), None),
            ])
            .with_pictures(crate::output_routing::PlanPictures {
                stores,
                canvas,
                preview_selection: Some(Arc::clone(&pvw)),
            });
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let cam = RoutedFeed::Source("cam".into());
    let cam2 = RoutedFeed::Source("cam2".into());
    for t in 0..5 {
        x.tick(t);
    }
    // cam2's newest tile is 8x16: not the canvas size.
    x.store2.publish(
        Nv12Image::solid(8, 16, 16, 128, 128, CanvasColor::default().output_tag()).unwrap(),
        pts(5),
    );
    let path = |output: &str, feed: &RoutedFeed| {
        let p = adapter.plan_slot(output, feed).unwrap();
        (p.path, p.converts, p.cost.needs_encoder)
    };
    assert_eq!(path("wide", &RoutedFeed::Program), (PlanPath::P1, 0, false));
    assert_eq!(path("wide", &cam), (PlanPath::P2, 0, true));
    assert_eq!(path("wide", &cam2), (PlanPath::P3, 1, true), "letterboxed");
    // M4: a canvas-sized cover output. A canvas-sized tile passes through
    // (any fit of an equal-size picture is the identity), another is P3.
    assert_eq!(path("cover", &cam), (PlanPath::P2, 0, true));
    assert_eq!(path("cover", &cam2), (PlanPath::P3, 1, true), "cover crop");
    // M2: PVW at a matching size is P2 whatever the feed format; at a
    // non-matching format P3.
    assert_eq!(path("wide", &RoutedFeed::Preview), (PlanPath::P2, 0, true));
    assert_eq!(path("cover", &RoutedFeed::Preview), (PlanPath::P2, 0, true));
    assert_eq!(path("tall", &RoutedFeed::Preview), (PlanPath::P3, 1, true));
    // Clean: the canvas picture; converted only on a formatted base key.
    assert_eq!(path("cover", &RoutedFeed::Clean), (PlanPath::P2, 0, true));
    assert_eq!(path("tall", &RoutedFeed::Clean), (PlanPath::P3, 1, true));
    // #368 merge: a routed layout is composed at the CANVAS size (never per
    // output format), so it is P2 exactly where Program/Clean are: a
    // canvas-sized base key; a formatted base key converts it (P3).
    let layout = RoutedFeed::Layout("L".into());
    assert_eq!(path("wide", &layout), (PlanPath::P2, 0, true));
    assert_eq!(path("cover", &layout), (PlanPath::P2, 0, true));
    assert_eq!(path("tall", &layout), (PlanPath::P3, 1, true));
    assert_eq!(path("tall", &cam), (PlanPath::P3, 1, true));
    // Take `tall` to the source: its (src:cam@format, settings) key goes live.
    x.h.try_take(take("t", 1, src())).unwrap();
    let mut now = take_until_applied(&mut x, &["t"], 6);
    assert_eq!(path("tall2", &cam), (PlanPath::P1, 0, false));
    // Review M5: the readback agrees with the plan. `tall`, carried by its
    // live (picture, format, settings) key, reads back P1 (not P3); a second
    // output taken onto that live key reads back P1 too.
    assert_eq!(adapter.current_path("tall"), Some(PlanPath::P1));
    for _ in 0..FORCE_FLOOR_TICKS {
        x.tick(now);
        now += 1;
    }
    x.h.try_take(take("t2", 2, src())).unwrap();
    take_until_applied(&mut x, &["t2"], now);
    assert_eq!(adapter.current_path("tall2"), Some(PlanPath::P1));
    // An output still on Program reads back P1 (its base key).
    assert_eq!(adapter.current_path("wide"), Some(PlanPath::P1));
}

// ---- #342 B3: live format reset (Reformat) ----

/// Records each output's windows (as `Rec`) AND its decoder-config changes.
#[derive(Default)]
struct ReformatRec {
    inner: Rec,
    changes: Vec<usize>,
}
impl WindowDelivery for ReformatRec {
    fn offer_window(
        &mut self,
        output: usize,
        generation: u64,
        packets: Vec<EncodedPacket>,
        span: std::time::Duration,
        now: Instant,
    ) -> Result<(), multiview_output::batch::EmissionError> {
        self.inner
            .offer_window(output, generation, packets, span, now)
    }
    fn report_loss(&mut self, _o: usize, _r: multiview_output::batch::OfferError) {}
    fn mark_discontinuity(&mut self, o: usize, _r: multiview_output::batch::OfferError) {
        self.changes.push(o);
    }
    fn take_discontinuity(&mut self, _o: usize) -> Option<multiview_output::batch::Discontinuity> {
        None
    }
    fn generation(&self, _o: usize) -> u64 {
        0
    }
    fn statuses(&self) -> Vec<crate::binding_delivery::BindingStatus> {
        Vec::new()
    }
    fn finish(&mut self) {}
    fn abort(&mut self) {}
}

/// A reformat key's encoder: one packet per tick, keyframe when forced or
/// first; its RAPs carry a parameter-set marker unlike the base key's, so a
/// move onto it is a decoder-config change.
struct ReformatEnc {
    forced: bool,
}
impl VideoEncodeWorker for ReformatEnc {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        let key = std::mem::take(&mut self.forced);
        Ok(vec![pkt(item.tick, key)])
    }
    fn reorder_bound(&self) -> ReorderBound {
        ReorderBound::NoReorder
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        Ok(Vec::new())
    }
    fn force_keyframe(&mut self) {
        self.forced = true;
    }
}
impl LiveEncoder for ReformatEnc {
    fn start_at(&mut self, _t0: u64) {
        self.forced = true;
    }
    fn time_base(&self) -> Rational {
        Rational::new(1, 5)
    }
    fn move_gate(&self) -> MoveGate {
        Box::new(|p| p.is_keyframe() && p.len() == 77)
    }
    fn parameter_sets(&self) -> Option<ParameterSets> {
        Some(Box::new(|p: &EncodedPacket| {
            if p.is_keyframe() {
                multiview_ffmpeg::idr::RapParameterSets::Sets(vec![9, 9, 9])
            } else {
                multiview_ffmpeg::idr::RapParameterSets::Absent
            }
        }))
    }
}

/// Every open, in order: (bus, ad-hoc settings; `None` = the rendition's).
type OpenLog = Arc<Mutex<Vec<(PictureBus, Option<ReformatSettings>)>>>;

/// A router + dispatcher harness for reformats: base key 0 (Program), the
/// given number of outputs, a reformat opener whose behaviour `mode` picks.
struct ReformatHarness {
    r: OutputRouter,
    h: OutputRoutingHandle,
    d: RenditionDispatcher,
    rec: ReformatRec,
    outcomes: Receiver<TakeOutcome>,
    base_force: Arc<AtomicU64>,
    opened: Arc<AtomicUsize>,
    /// Every open, in order: the (bus, ad-hoc settings) the opener was
    /// asked for (`None` settings = the rendition's, review M-2).
    opens: OpenLog,
    /// Source "cam", published every tick.
    store: Arc<TileStore<Nv12Image>>,
    /// The aux back-off flag (§7, #383): raised = the aux cadence is halved.
    halved: Arc<AtomicBool>,
}

#[derive(Clone, Copy)]
enum OpenMode {
    Ok,
    Fail,
    Wedge,
}

fn reformat_harness(outputs: usize, _max: usize, mode: OpenMode) -> ReformatHarness {
    let base_force = Arc::new(AtomicU64::new(NO_FORCE));
    let opened = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&opened);
    // The sender lives in the opener closure for the router's life, so a
    // wedged open blocks until the run ends (never a disconnect).
    let (wedge_tx, wedge_rx) = mpsc::channel::<()>();
    let wedge_rx = Mutex::new(wedge_rx);
    let halved = Arc::new(AtomicBool::new(false));
    let opens: OpenLog = Arc::default();
    let log = Arc::clone(&opens);
    let take_log = Arc::clone(&opens);
    let store = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
    let lookup = Arc::clone(&store);
    let reformat_open: ReformatOpenFn = Box::new(move |settings, bus| {
        log.lock()
            .unwrap()
            .push((bus.clone(), Some(settings.clone())));
        let _keep_sender = &wedge_tx;
        counter.fetch_add(1, Ordering::SeqCst);
        match mode {
            OpenMode::Ok => {
                let enc: Box<dyn LiveEncoder> = Box::new(ReformatEnc { forced: false });
                Ok(enc)
            }
            OpenMode::Fail => Err(OpenError::Failed("injected open failure".to_owned())),
            OpenMode::Wedge => {
                // Blocks the opener forever (the sender is leaked).
                let _ = wedge_rx.lock().unwrap().recv();
                Err(OpenError::Failed("unreachable".to_owned()))
            }
        }
    });
    let (r, h) = OutputRouter::new_with_openers(
        RouterConfig {
            cadence: CADENCE,
            gop: 5,
            base_keys: vec![0; outputs],
            base_force: vec![Arc::clone(&base_force)],
            has_preview: false,
            formats: Vec::new(),
            boot_retry: BootRetryPolicy::default(),
            live_reset: vec![true; outputs],
            passthrough: Vec::new(),
            max_aux_canvases: crate::output_routing::DEFAULT_MAX_AUX_CANVASES,
            follows: Vec::new(),
        },
        AuxWiring {
            feeds: Arc::new(SwapCell::from_pointee(Vec::new())),
            active: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            dropped: Arc::new(AtomicU64::new(0)),
            sent: Arc::new(AtomicU64::new(0)),
            stores: Arc::new(move |id: &str| (id == "cam").then(|| Arc::clone(&lookup))),
            preview_selection: None,
            halved: Arc::clone(&halved),
            sizing: None,
            source_sizing: None,
        },
        Box::new(move |_, bus| {
            take_log.lock().unwrap().push((bus.clone(), None));
            let enc: Box<dyn LiveEncoder> = Box::new(ReformatEnc { forced: false });
            Ok(enc)
        }),
        Some(reformat_open),
    )
    .unwrap();
    let outcomes = h.outcomes().unwrap();
    ReformatHarness {
        r,
        h,
        d: dispatcher(outputs),
        rec: ReformatRec::default(),
        outcomes,
        base_force,
        opened,
        opens,
        store,
        halved,
    }
}

impl ReformatHarness {
    fn tick(&mut self, t: u64) {
        self.store.publish(
            Nv12Image::solid(16, 16, 16, 128, 128, CanvasColor::default().output_tag()).unwrap(),
            pts(t),
        );
        self.r
            .drain_live_events(&mut self.d, &mut self.rec)
            .unwrap();
        if let Some(prev) = t.checked_sub(1) {
            let ns = i128::from(prev + 1) * TICK_NS;
            let forced = take_force(&self.base_force, prev);
            self.d
                .dispatch(
                    DispatchEvent::Video {
                        key_index: 0,
                        tick: prev,
                        timebase: Rational::new(1, 5),
                        packets: vec![pkt(prev, forced || prev % 5 == 0)],
                        watermark: Some(crate::rendition_workers::DtsWatermark {
                            complete_before_ns: ns,
                        }),
                    },
                    Instant::now(),
                    &mut self.rec,
                )
                .unwrap();
        }
        if let Some(slot) = self.r.slot(&PictureBus::Source("cam".to_owned())) {
            slot.latest
                .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                    tick: t,
                    generation: 1,
                    frame: canvas(),
                })));
        }
        self.r.publish_clean(t, &canvas());
        self.r.publish_program(t, &canvas());
        self.r
            .on_tick(t, pts(t), &mut self.d, &mut self.rec)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        settle_workers(&self.r, SETTLE_BOUND);
    }
    fn reformat(&self, op: &str, output: usize) {
        self.h
            .try_reformat(Reformat {
                operation_id: op.to_owned(),
                output_index: output,
                settings: ReformatSettings {
                    codec_name: "mpeg2video".to_owned(),
                    width: 8,
                    height: 16,
                    bit_rate: 1_000_000,
                    base_format: Some(crate::routing_aux::AuxFormat::new(
                        8,
                        16,
                        multiview_config::OutputFit::new(
                            multiview_config::OutputFitMode::Cover,
                            multiview_config::Anchor::Center,
                        ),
                    )),
                },
                feed_format: None,
                principal: "p".to_owned(),
            })
            .unwrap();
    }
    fn windows_of(&self, o: usize) -> Vec<i64> {
        self.rec
            .inner
            .windows
            .iter()
            .filter(|w| w.0 == o)
            .filter_map(|w| w.1.first().map(|p| p.0))
            .collect()
    }
    fn results(&self) -> Vec<(String, TakeResult, u64)> {
        self.outcomes
            .try_iter()
            .map(|o| (o.operation_id, o.outcome, o.tick))
            .collect()
    }
}

/// Reformat moves ONLY that output, at a flagged IDR (one decoder-config
/// change on that output, none on the other), make-before-break (its PTS
/// steps by one tick across the move), the new key is its base key from
/// then on, and the other output keeps the base key, untouched.
#[test]
fn a_reformat_moves_only_that_output_at_a_flagged_idr_and_pins_its_new_key() {
    let mut x = reformat_harness(2, 6, OpenMode::Ok);
    for t in 0..5 {
        x.tick(t);
    }
    x.reformat("rf", 1);
    let mut applied = None;
    let mut t = 5;
    while t < 5 + REFORMAT_DEADLINE_TICKS && applied.is_none() {
        x.tick(t);
        applied = x
            .results()
            .into_iter()
            .find(|(op, r, _)| op == "rf" && *r == TakeResult::ResetApplied)
            .map(|(_, _, at)| at);
        t += 1;
    }
    let at = applied.expect("the reformat applied");
    for t2 in t..t + 10 {
        x.tick(t2);
    }
    let new_key = x.d.binding_video_key(1).unwrap();
    assert_ne!(new_key, 0, "output 1 moved to the new key");
    assert_eq!(x.d.binding_video_key(0), Some(0), "output 0 untouched");
    assert_eq!(
        x.r.cfg.base_keys,
        vec![0, new_key],
        "the new key is output 1's base"
    );
    assert_eq!(
        x.rec.changes,
        vec![1],
        "exactly one flagged change, on output 1"
    );
    // Make-before-break: output 1 has one window per tick across the move.
    let o1 = x.windows_of(1);
    assert!(o1.windows(2).all(|w| w[1] == w[0] + 1), "{o1:?}");
    assert!(o1.contains(&i64::try_from(at).unwrap()));
    let o0 = x.windows_of(0);
    assert!(o0.windows(2).all(|w| w[1] == w[0] + 1), "{o0:?}");
    assert_eq!(x.r.reformats_in_flight(), 0);
    // A take back to Program lands on the NEW base key (+0 encoders).
    x.h.try_take(take("back", 1, PictureBus::Program)).unwrap();
    for t2 in t + 10..t + 20 {
        x.tick(t2);
    }
    assert_eq!(x.d.binding_video_key(1), Some(new_key));
    // The pinned key never lingers out from under its output.
    for t2 in t + 20..t + 20 + LINGER_TICKS + 5 {
        x.tick(t2);
    }
    assert_eq!(x.d.binding_video_key(1), Some(new_key));
    assert!(!x.d.is_key_failed(new_key));
}

/// Review M-3: a reformat of an output on Clean makes a key rendering Clean
/// its base key. A fallback-style move landing on that key with no take
/// pending must report Clean, not Program (`bus_of_key` resolves the live
/// key's own bus before `base_keys`).
#[test]
fn a_reformatted_clean_key_reports_its_own_bus() {
    let mut x = reformat_harness(1, 6, OpenMode::Ok);
    x.r.cfg.has_preview = true;
    let mut t = 0;
    let mut seen = Vec::new();
    let mut run = |x: &mut ReformatHarness, t: &mut u64, op: &str, want: &TakeResult| {
        let until = *t + REFORMAT_DEADLINE_TICKS;
        while *t < until
            && !seen
                .iter()
                .any(|(o, r, _): &(String, TakeResult, u64)| o == op && r == want)
        {
            x.tick(*t);
            *t += 1;
            seen.extend(x.results());
        }
        assert!(
            seen.iter().any(|(o, r, _)| o == op && r == want),
            "{op}: {seen:?}"
        );
    };
    x.h.try_take(take("clean", 0, PictureBus::Clean)).unwrap();
    run(&mut x, &mut t, "clean", &TakeResult::Applied);
    x.reformat("rf", 0);
    run(&mut x, &mut t, "rf", &TakeResult::ResetApplied);
    let key = x.d.binding_video_key(0).unwrap();
    assert_eq!(
        x.r.cfg.base_keys,
        vec![key],
        "the Clean key is the base key"
    );
    assert_eq!(x.r.bus_of_key(key), Some(PictureBus::Clean));
}

/// Review M-2: after a reset, a take of a source opens its encoder at the
/// RESET's settings (codec, size, bit rate), not the rendition's: the base
/// key is no longer the output's settings index.
#[test]
fn a_source_take_after_a_reset_opens_at_the_reset_settings() {
    let mut x = reformat_harness(2, 6, OpenMode::Ok);
    let mut t = 0;
    let mut seen = Vec::new();
    let mut run = |x: &mut ReformatHarness, t: &mut u64, op: &str, want: &TakeResult| {
        let until = *t + REFORMAT_DEADLINE_TICKS;
        while *t < until
            && !seen
                .iter()
                .any(|(o, r, _): &(String, TakeResult, u64)| o == op && r == want)
        {
            x.tick(*t);
            *t += 1;
            seen.extend(x.results());
        }
        assert!(
            seen.iter().any(|(o, r, _)| o == op && r == want),
            "{op}: {seen:?}"
        );
    };
    x.reformat("rf", 1);
    run(&mut x, &mut t, "rf", &TakeResult::ResetApplied);
    let reset = x.opens.lock().unwrap().last().cloned().unwrap().1;
    assert!(reset.is_some(), "the reset opened at its own settings");
    let cam = PictureBus::Source("cam".to_owned());
    x.h.try_take(take("src", 1, cam.clone())).unwrap();
    run(&mut x, &mut t, "src", &TakeResult::Applied);
    let (bus, settings) = x.opens.lock().unwrap().last().cloned().unwrap();
    assert_eq!(bus, cam);
    let settings = settings.expect("opened at the reset's settings, not the rendition's");
    assert_eq!(
        (settings.width, settings.height, settings.bit_rate),
        (8, 16, 1_000_000)
    );
    // The other output's source take still opens at the rendition (and is
    // never shared with the reset output's key).
    // Another principal: "p" spent its budget (2) on the reset key and
    // this one (review X1).
    let mut other = take("src0", 0, cam.clone());
    other.principal = "q".to_owned();
    x.h.try_take(other).unwrap();
    run(&mut x, &mut t, "src0", &TakeResult::Applied);
    assert_eq!(x.opens.lock().unwrap().last().cloned(), Some((cam, None)));
    assert_ne!(x.d.binding_video_key(0), x.d.binding_video_key(1));
}

/// Review V1: a reformat whose forced move is pending (its key has sent
/// events) is refused/superseded, so its key retires: the reset output keeps
/// exactly one NON-EMPTY video window per tick (never an empty window from
/// the emptied stage), and the superseding reformat still lands.
#[test]
fn a_refused_reformat_move_never_leaves_the_output_an_empty_window() {
    let mut x = reformat_harness(2, 6, OpenMode::Ok);
    let mut t = 0;
    for _ in 0..5 {
        x.tick(t);
        t += 1;
    }
    x.reformat("a", 1);
    let until = t + REFORMAT_DEADLINE_TICKS;
    while t < until && x.d.pending_video_move(1).is_none() {
        x.tick(t);
        t += 1;
    }
    assert!(
        x.d.pending_video_move(1).is_some(),
        "the forced move is pending"
    );
    // Supersede it: the pending move is cancelled and its key retires.
    x.reformat("b", 1);
    let mut seen = Vec::new();
    let until = t + REFORMAT_DEADLINE_TICKS;
    while t < until
        && !seen
            .iter()
            .any(|(o, r, _): &(String, TakeResult, u64)| o == "b" && *r == TakeResult::ResetApplied)
    {
        x.tick(t);
        t += 1;
        seen.extend(x.results());
    }
    assert!(
        seen.iter().any(
            |(o, r, _)| o == "a" && *r == TakeResult::ResetRefused(ReformatRefusal::Superseded)
        ),
        "{seen:?}"
    );
    for t2 in t..t + 10 {
        x.tick(t2);
    }
    let windows: Vec<&Vec<(i64, bool)>> = x
        .rec
        .inner
        .windows
        .iter()
        .filter(|w| w.0 == 1)
        .map(|w| &w.1)
        .collect();
    assert!(
        windows.iter().all(|w| !w.is_empty()),
        "no empty video window on the reset output"
    );
    let firsts: Vec<i64> = windows.iter().map(|w| w[0].0).collect();
    assert!(firsts.windows(2).all(|w| w[1] == w[0] + 1), "{firsts:?}");
}

/// A second reformat of the same output retires the first reformat's key
/// once nothing uses it (it lingers out like any unused live key).
#[test]
fn the_old_reformat_key_retires_after_a_second_reformat() {
    let mut x = reformat_harness(1, 6, OpenMode::Ok);
    let mut t = 0;
    for op in ["first", "second"] {
        x.reformat(op, 0);
        let mut done = false;
        let until = t + REFORMAT_DEADLINE_TICKS;
        while t < until && !done {
            x.tick(t);
            done = x
                .results()
                .iter()
                .any(|(o, r, _)| o == op && *r == TakeResult::ResetApplied);
            t += 1;
        }
        assert!(done, "{op} applied");
        if op == "first" {
            // Past the forced-IDR floor before the next reformat.
            for _ in 0..FORCE_FLOOR_TICKS {
                x.tick(t);
                t += 1;
            }
        }
    }
    let second = x.d.binding_video_key(0).unwrap();
    let first: Vec<usize> =
        x.r.dynamic_keys()
            .iter()
            .map(|k| k.3)
            .filter(|&k| k != second)
            .collect();
    assert_eq!(first.len(), 1, "the first key still lingers");
    for _ in 0..LINGER_TICKS + 5 {
        x.tick(t);
        t += 1;
    }
    assert!(x.d.is_key_failed(first[0]), "the old key retired");
    assert_eq!(x.d.binding_video_key(0), Some(second));
    assert_eq!(x.r.dynamic_keys().len(), 1);
}

/// Refusals: a kind without in-band parameter sets is `restart-required`;
/// the encoder cap is `capacity`; neither opens anything nor moves the output.
#[test]
fn reformat_refusals_restart_required_and_capacity() {
    // Out-of-band output (fMP4/FLV/SDP): restart required.
    let mut x = reformat_harness(1, 6, OpenMode::Ok);
    x.d = RenditionDispatcher::new(DispatchConfig {
        video_count: 1,
        audio_count: 0,
        video_time_base: vec![DtsTimeBase { num: 1, den: 5 }],
        audio_time_base: Vec::new(),
        bindings: vec![BindingConfig {
            output_index: 0,
            video_key: Some(0),
            audio_tracks: Vec::new(),
            program_stage: 0,
            inband_parameter_changes_ok: false,
            follows: None,
        }],
        first_tick: 0,
        cadence: CADENCE,
        video_move_gates: vec![Some(Box::new(|p: &EncodedPacket| p.is_keyframe()))],
    })
    .unwrap();
    x.reformat("oob", 0);
    x.tick(0);
    assert_eq!(
        x.results(),
        vec![(
            "oob".to_owned(),
            TakeResult::ResetRefused(ReformatRefusal::RestartRequired),
            0
        )]
    );
    // Capacity: the open queue is full, so the reformat cannot open.
    let mut x = reformat_harness(1, 0, OpenMode::Ok);
    x.r.fill_open_queue_for_test();
    x.reformat("cap", 0);
    x.tick(0);
    assert_eq!(
        x.results(),
        vec![(
            "cap".to_owned(),
            TakeResult::ResetRefused(ReformatRefusal::Capacity),
            0
        )]
    );
    assert_eq!(x.opened.load(Ordering::SeqCst), 0, "nothing opened");
    assert_eq!(x.d.binding_video_key(0), Some(0));
}

/// Review X1, amended by ADR-0122: a landed reformat key stays charged to
/// its principal, and a caller count does not refuse the next one. A full
/// open queue does.
#[test]
fn reformats_count_against_the_principals_budget() {
    let mut x = reformat_harness(3, 6, OpenMode::Ok);
    let mut t = 0;
    let outcome = |x: &mut ReformatHarness, op: &str, output: usize, t: &mut u64| {
        x.reformat(op, output);
        let until = *t + REFORMAT_DEADLINE_TICKS;
        while *t < until {
            x.tick(*t);
            *t += 1;
            if let Some((_, r, _)) = x.results().into_iter().find(|(o, _, _)| o == op) {
                return r;
            }
        }
        panic!("{op}: no outcome");
    };
    assert_eq!(outcome(&mut x, "a", 0, &mut t), TakeResult::ResetApplied);
    assert_eq!(outcome(&mut x, "b", 1, &mut t), TakeResult::ResetApplied);
    // Two landed reformat keys do not spend a caller budget. The third
    // is refused only because the open queue is full.
    x.r.fill_open_queue_for_test();
    assert_eq!(
        outcome(&mut x, "c", 2, &mut t),
        TakeResult::ResetRefused(ReformatRefusal::Capacity)
    );
    assert_eq!(
        x.d.binding_video_key(2),
        Some(0),
        "output 2 kept its format"
    );
}

/// Review M-1: only an output the pipeline marks live-resettable (HLS with
/// TS segments) resets live; any other (SRT, RIST, …: `live_reset` false)
/// is `restart-required` even though its container is in band.
#[test]
fn a_reformat_of_a_non_hls_output_is_restart_required() {
    let mut x = reformat_harness(2, 6, OpenMode::Ok);
    x.r.cfg.live_reset = vec![true, false];
    x.reformat("srt", 1);
    x.tick(0);
    assert_eq!(
        x.results(),
        vec![(
            "srt".to_owned(),
            TakeResult::ResetRefused(ReformatRefusal::RestartRequired),
            0
        )]
    );
    assert_eq!(x.opened.load(Ordering::SeqCst), 0);
}

/// A reformat whose open fails or wedges leaves the output on its old key
/// (old format) and is refused (at once, or at the deadline); the base keeps
/// delivering one window per tick.
#[test]
fn a_failed_or_wedged_reformat_open_leaves_the_old_format() {
    for mode in [OpenMode::Fail, OpenMode::Wedge] {
        let mut x = reformat_harness(1, 6, mode);
        x.reformat("rf", 0);
        let mut refused = None;
        let mut t = 0;
        while t < REFORMAT_DEADLINE_TICKS + 5 && refused.is_none() {
            x.tick(t);
            refused = x
                .results()
                .into_iter()
                .find(|(op, _, _)| op == "rf")
                .map(|(_, r, at)| (r, at));
            t += 1;
        }
        let (result, at) = refused.expect("refused");
        assert_eq!(
            result,
            TakeResult::ResetRefused(ReformatRefusal::EncoderNotReady)
        );
        assert!(at <= REFORMAT_DEADLINE_TICKS, "within the deadline: {at}");
        assert_eq!(x.d.binding_video_key(0), Some(0), "old format kept");
        assert_eq!(x.r.cfg.base_keys, vec![0]);
        assert_eq!(x.r.reformats_in_flight(), 0);
        let o0 = x.windows_of(0);
        assert!(o0.windows(2).all(|w| w[1] == w[0] + 1), "{o0:?}");
        assert_eq!(x.r.dynamic_keys().len(), 0, "no key leaked");
    }
}

/// Chaos (§12.10): 200 reformats at output 1 interleaved with takes at output
/// 0 never move the clock (one window per tick on both outputs, the base
/// untouched), never put more than one reformat in flight, and every
/// reformat is accounted for exactly once: busy at the mailbox, or settled
/// (most superseded, at most a couple applied).
#[test]
fn a_reformat_flood_keeps_one_in_flight_and_the_other_output_untouched() {
    let mut x = reformat_harness(2, 6, OpenMode::Ok);
    let mut max_in_flight = 0;
    let mut sent = 0;
    let mut busy = 0;
    let mut results = Vec::new();
    let mut t = 0;
    while sent < 200 {
        // Four reformats a tick (the mailbox holds 8), a take every 10 ticks.
        for _ in 0..4 {
            if sent < 200 {
                let enqueued = x.h.try_reformat(Reformat {
                    operation_id: format!("rf{sent}"),
                    output_index: 1,
                    settings: ReformatSettings {
                        codec_name: "mpeg2video".to_owned(),
                        width: 8,
                        height: 16,
                        bit_rate: 1_000_000,
                        base_format: None,
                    },
                    feed_format: None,
                    principal: "p".to_owned(),
                });
                busy += usize::from(enqueued.is_err());
                sent += 1;
            }
        }
        if t % 10 == 0 {
            let _ =
                x.h.try_take(take(&format!("tk{t}"), 0, PictureBus::Program));
        }
        x.tick(t);
        results.extend(x.results());
        max_in_flight = max_in_flight.max(x.r.reformats_in_flight());
        t += 1;
    }
    for _ in 0..REFORMAT_DEADLINE_TICKS {
        x.tick(t);
        results.extend(x.results());
        max_in_flight = max_in_flight.max(x.r.reformats_in_flight());
        t += 1;
    }
    assert!(
        max_in_flight <= 1,
        "at most one reformat in flight per output"
    );
    let applied = results
        .iter()
        .filter(|(op, r, _)| op.starts_with("rf") && *r == TakeResult::ResetApplied)
        .count();
    let refused = results
        .iter()
        .filter(|(op, r, _)| op.starts_with("rf") && matches!(r, TakeResult::ResetRefused(_)))
        .count();
    // Review V-low: every outcome reached the relay (none dropped on a full
    // outcome queue), so the tally below is exact.
    assert_eq!(x.h.snapshot().dropped_outcomes, 0, "no outcome dropped");
    assert_eq!(
        applied + refused + busy,
        200,
        "{applied} + {refused} + {busy}"
    );
    assert!(
        applied <= 2,
        "the flood collapses onto the last one: {applied}"
    );
    assert_eq!(x.r.reformats_in_flight(), 0);
    // The other output: one window per tick, on the base key, all along.
    let o0 = x.windows_of(0);
    assert_eq!(o0.len(), usize::try_from(t).unwrap() - 1, "one per tick");
    assert!(o0.windows(2).all(|w| w[1] == w[0] + 1));
    assert_eq!(x.d.binding_video_key(0), Some(0));
    let o1 = x.windows_of(1);
    assert!(
        o1.windows(2).all(|w| w[1] == w[0] + 1),
        "output 1 never skips a tick"
    );
}

fn layout_bus(id: &str) -> PictureBus {
    use multiview_core::layout::{Canvas, Cell, Layout};
    PictureBus::Layout(crate::routing_aux::LayoutRef::new(Arc::new(
        crate::aux_layout::RoutedLayout {
            cell_indices: std::collections::HashMap::new(),
            feedback: None,
            sampling: multiview_config::layout_doc::RoutedSampling::Reference,
            id: id.to_owned(),
            layout: Layout {
                name: id.to_owned(),
                canvas: Canvas {
                    width: 16,
                    height: 16,
                    fps_num: 5,
                    fps_den: 1,
                },
                cells: vec![Cell {
                    w: 1.0,
                    h: 1.0,
                    source: Some("cam".to_owned()),
                    ..Cell::default()
                }],
            },
            slates: vec![multiview_config::FailoverSlate::Black],
            audio: multiview_config::LayoutAudio::default(),
            overlays: multiview_config::LayoutOverlays::none(),
            revision: crate::output_routing::next_layout_revision(),
        },
    )))
}

impl Harness {
    /// One tick with the aux thread "composing" every active layout bus.
    fn tick_layouts(&mut self, t: u64, buses: &[PictureBus]) {
        for bus in buses {
            if let Some(slot) = self.r.slot(bus) {
                slot.latest
                    .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                        tick: t,
                        generation: 1,
                        frame: canvas(),
                    })));
            }
        }
        self.tick(t);
    }
}

#[test]
fn history_preflight_fails_closed_between_inbox_drain_and_snapshot() {
    let mut x = harness(1, 2, None);
    x.tick(0);
    let PictureBus::Layout(edit) = layout_bus("offline") else {
        panic!("layout fixture")
    };
    x.h.try_layout_change(LayoutChange::Edited(edit)).unwrap();
    assert!(x.h.history_edit_fits("offline", 384));
    x.r.drain_layout_changes(1, &mut x.d);
    assert!(!x.h.history_edit_fits("offline", 384));
    x.tick(1);
    assert!(x.h.history_edit_fits("offline", 384));
    program_is_contiguous(&x, 1);
}

#[test]
fn history_admission_counts_concurrent_primes_and_retains_the_airing_writer() {
    let mut x = harness(3, 6, None);
    let wall = |id: &str| {
        let PictureBus::Layout(mut layout) = layout_bus(id) else {
            panic!("layout fixture")
        };
        let body = Arc::make_mut(&mut layout.body);
        body.layout.canvas.width = 3840;
        body.layout.canvas.height = 2160;
        body.cell_indices.insert("echo".into(), 0);
        body.layout.cells[0].source = None;
        // Eleven prior frames and one spare: 149,299,200 B per writer.
        PictureBus::Layout(
            layout
                .with_clean_feedback([("echo", 11)], usize::MAX)
                .unwrap(),
        )
    };
    let first = wall("first");
    let second = wall("second");
    let mut grouped = harness(3, 6, None);
    grouped.tick(0);
    grouped
        .h
        .try_take_set(take_set(
            "over-set",
            "p",
            &[(1, first.clone()), (2, second.clone())],
            None,
        ))
        .unwrap();
    grouped.tick(1);
    assert_eq!(
        grouped.results(),
        vec![TakeResult::Refused(RefuseReason::Capacity); 2]
    );
    assert!(grouped.r.slot(&first).is_none() && grouped.r.slot(&second).is_none());
    x.tick(0);
    x.h.try_take(take("prime", 0, first.clone())).unwrap();
    x.h.try_take(take("over", 1, second.clone())).unwrap();
    x.tick(1);
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::Capacity)]
    );
    assert!(x.r.slot(&second).is_none());
    assert!(x.h.history_edit_fits("first", 149_299_200));
    // An offline template consumes nothing until taken.
    assert!(x.h.history_edit_fits("second", 149_299_200));
    assert!(!x.h.history_take_fits(&[("second", 149_299_200)]));
    assert!(x
        .h
        .history_take_fits(&[("first", 149_299_200), ("first", 149_299_200)]));
    let mut t = 2;
    while x.r.outputs[0].bus != first {
        assert!(t < OPEN_DEADLINE_TICKS);
        x.tick_layouts(t, std::slice::from_ref(&first));
        t += 1;
    }
    assert_eq!(x.results(), vec![TakeResult::Applied]);
    let key = x.d.binding_video_key(0);
    x.h.try_take(take("replace", 0, second.clone())).unwrap();
    x.tick_layouts(t, std::slice::from_ref(&first));
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::Capacity)]
    );
    assert_eq!(x.d.binding_video_key(0), key);
    assert!(x.r.slot(&second).is_none());
    for _ in 0..FORCE_FLOOR_TICKS {
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(&first));
    }
    x.h.try_take(take("share", 2, first.clone())).unwrap();
    let start = t;
    while x.r.outputs[2].bus != first {
        assert!(t < start + OPEN_DEADLINE_TICKS);
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(&first));
    }
    assert_eq!(x.results(), vec![TakeResult::Applied]);
    assert_eq!(x.d.binding_video_key(2), key);
    // A second composing canvas without a store can gain one only if the
    // simultaneous prime fits. Two outputs on first pay just once.
    let plain = layout_bus("plain");
    x.h.try_take(take("plain", 1, plain.clone())).unwrap();
    t += 1;
    x.tick_layouts(t, std::slice::from_ref(&first));
    assert!(x
        .h
        .history_edit_fits("plain", crate::routing_aux::MAX_HISTORY_BYTES - 149_299_200));
    assert!(!x.h.history_edit_fits(
        "plain",
        crate::routing_aux::MAX_HISTORY_BYTES - 149_299_200 + 1
    ));
    let PictureBus::Layout(edit) = wall("plain") else {
        panic!("layout fixture")
    };
    x.h.try_layout_change(LayoutChange::Edited(edit)).unwrap();
    assert!(!x.h.history_edit_fits("first", 149_299_200));
    program_is_contiguous(&x, t);
}

/// ADR-0108 slice 3 admission and failure (design §7, §4.4): with
/// `max_aux_canvases = 1`, a second distinct layout is refused `Capacity`
/// while the first composes; a second output on the SAME layout shares its
/// canvas (and encoder: +0); the aux thread failing moves every output on a
/// layout back to Program at once, and Program never misses a window.
#[test]
fn layout_canvases_are_admitted_shared_and_fall_back_when_aux_fails() {
    let mut x = harness(3, 6, None);
    x.r.cfg.max_aux_canvases = 1;
    let (l1, l2) = (layout_bus("L1"), layout_bus("L2"));
    let buses = [l1.clone(), l2.clone()];
    let mut t = 0;
    x.tick_layouts(t, &buses);
    x.h.try_take(take("one", 1, l1.clone())).unwrap();
    let mut got = Vec::new();
    while !got
        .iter()
        .any(|(op, r)| op == "one" && *r == TakeResult::Applied)
    {
        t += 1;
        x.tick_layouts(t, &buses);
        got.extend(x.outcomes.try_iter().map(|o| (o.operation_id, o.outcome)));
        assert!(t < 60, "{got:?}");
    }
    assert_eq!(x.h.snapshot().aux_canvases, vec!["aux:L1".to_owned()]);
    assert!(
        x.aux_active.load(Ordering::Acquire),
        "the aux thread is woken"
    );
    // A second layout: refused at the cap, output 2 keeps Program.
    x.h.try_take(take("two", 2, l2.clone())).unwrap();
    t += 1;
    x.tick_layouts(t, &buses);
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::Capacity)]
    );
    assert_eq!(x.d.binding_video_key(2), Some(0));
    // The same layout on output 2 shares the canvas and the encoder (past
    // the per-key forced-IDR floor: the fake encoder has no natural IDR).
    for _ in 0..FORCE_FLOOR_TICKS {
        t += 1;
        x.tick_layouts(t, &buses);
    }
    let keys = x.d.video_key_count();
    x.h.try_take(take("share", 2, l1.clone())).unwrap();
    let mut shared = false;
    let mut seen = Vec::new();
    for _ in 0..60 {
        t += 1;
        x.tick_layouts(t, &buses);
        seen.extend(x.outcomes.try_iter().map(|o| (o.operation_id, o.outcome)));
        if seen
            .iter()
            .any(|(op, r)| op == "share" && *r == TakeResult::Applied)
        {
            shared = true;
            break;
        }
    }
    assert!(
        shared,
        "the second output joins the composing layout: {seen:?}"
    );
    assert_eq!(x.d.video_key_count(), keys, "+0 encoders");
    assert_eq!(x.h.snapshot().aux_canvases, vec!["aux:L1".to_owned()]);
    // Both outputs read ONE aux feed (one slot, so one compose and one
    // overlay bake per tick, shared by every subscriber).
    let feeds = x.r.aux.feeds.load();
    let on_l1: Vec<_> = feeds.iter().filter(|f| f.bus == l1).collect();
    assert_eq!(on_l1.len(), 1, "one feed for the shared layout");
    assert!(
        on_l1[0].format.is_none(),
        "composed at the canvas, no per-output format"
    );
    // Output 1 moving from L1 to L2 is still refused: output 2 holds L1.
    x.h.try_take(take("swap", 1, l2.clone())).unwrap();
    t += 1;
    x.tick_layouts(t, &buses);
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::Capacity)]
    );
    // The aux thread dies: both layout outputs fall back to Program at once.
    x.failed.store(true, Ordering::Release);
    t += 1;
    x.tick_layouts(t, &buses);
    let fallen = x.results();
    assert_eq!(
        fallen,
        vec![TakeResult::Fallback(FallbackReason::AuxFailed); 2],
        "{fallen:?}"
    );
    for _ in 0..5 {
        t += 1;
        x.tick_layouts(t, &buses);
    }
    assert_eq!(x.d.binding_video_key(1), Some(0));
    assert_eq!(x.d.binding_video_key(2), Some(0));
    assert_eq!(
        x.windows_of(0).len(),
        usize::try_from(t).unwrap(),
        "Program never missed a window"
    );
}

/// A layout whose canvas stops publishing (every cell's tile store wedged is
/// NOT this: dead cells show slates; this is the aux canvas itself holding)
/// degrades at 60 held ticks and falls back at 150, like any aux bus.
#[test]
fn a_held_layout_canvas_degrades_then_falls_back() {
    let mut x = harness(2, 6, None);
    let l1 = layout_bus("L1");
    let mut t = 0;
    x.tick_layouts(t, std::slice::from_ref(&l1));
    x.h.try_take(take("one", 1, l1.clone())).unwrap();
    while !x
        .outcomes
        .try_iter()
        .any(|o| o.outcome == TakeResult::Applied)
    {
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(&l1));
        assert!(t < 60);
    }
    let held_from = t + 1;
    let mut fell = None;
    for _ in 0..FALLBACK_AFTER_TICKS + 5 {
        t += 1;
        x.tick(t); // nothing composes the layout any more
        if x.outcomes
            .try_iter()
            .any(|o| o.outcome == TakeResult::Fallback(FallbackReason::AuxFailed))
        {
            fell = Some(t);
            break;
        }
    }
    assert_eq!(fell.map(|f| f - held_from + 1), Some(FALLBACK_AFTER_TICKS));
    for _ in 0..10 {
        t += 1;
        x.tick(t);
    }
    assert_eq!(
        x.d.binding_video_key(1),
        Some(0),
        "back on Program at a RAP"
    );
}

/// #368 review (lens 1 #3): a re-take of a composing layout with an edited
/// body swaps the body the aux thread composes and requests an IDR on that
/// layout's encoder, so the edited picture starts on a random-access point.
#[test]
fn a_re_take_of_an_edited_layout_swaps_the_body_and_requests_an_idr() {
    let mut x = harness(2, 6, None);
    let first = layout_bus("L1");
    let mut t = 0;
    x.tick_layouts(t, std::slice::from_ref(&first));
    x.h.try_take(take("one", 1, first.clone())).unwrap();
    while !x
        .outcomes
        .try_iter()
        .any(|o| o.outcome == TakeResult::Applied)
    {
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(&first));
        assert!(t < 60);
    }
    // Past the per-key forced-IDR floor.
    for _ in 0..FORCE_FLOOR_TICKS {
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(&first));
    }
    let edited = layout_bus("L1");
    let (PictureBus::Layout(old), PictureBus::Layout(new)) = (&first, &edited) else {
        panic!("layout buses");
    };
    assert!(!Arc::ptr_eq(&old.body, &new.body), "a new body");
    x.h.try_take(take("edit", 1, edited.clone())).unwrap();
    t += 1;
    x.tick_layouts(t, std::slice::from_ref(&edited));
    let composing = x.r.aux.feeds.load();
    let body = composing
        .iter()
        .find_map(|f| match &f.bus {
            PictureBus::Layout(l) => Some(Arc::clone(&l.body)),
            _ => None,
        })
        .expect("the layout still composes");
    assert!(
        Arc::ptr_eq(&body, &new.body),
        "the aux thread composes the edit"
    );
    assert_eq!(
        x.r.last_forced.get(&x.r.dynamic[0].key).copied(),
        Some(t + 1),
        "an IDR is requested on the layout's encoder"
    );
}

/// #368 x B3: a reformat of an output on a routed LAYOUT re-keys it exactly
/// like Program/Clean: a layout is composed at the canvas only, so the new
/// key reads the canvas-sized layout feed (format `None`, never the reset's
/// feed format) and its worker converts to the new base format; the opener
/// sees the layout bus, and the reset applies with the new key as base.
#[test]
fn a_reformat_of_an_output_on_a_layout_rekeys_the_canvas_layout_feed() {
    let mut x = reformat_harness(1, 6, OpenMode::Ok);
    let layout = layout_bus("L1");
    let publish = |x: &mut ReformatHarness, t: u64| {
        if let Some(slot) = x.r.slot(&layout) {
            slot.latest
                .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                    tick: t,
                    generation: 1,
                    frame: canvas(),
                })));
        }
    };
    let mut t = 0;
    let mut seen: Vec<(String, TakeResult, u64)> = Vec::new();
    x.h.try_take(take("lay", 0, layout.clone())).unwrap();
    while t < REFORMAT_DEADLINE_TICKS
        && !seen
            .iter()
            .any(|(o, r, _)| o == "lay" && *r == TakeResult::Applied)
    {
        publish(&mut x, t);
        x.tick(t);
        t += 1;
        seen.extend(x.results());
    }
    assert!(
        seen.iter()
            .any(|(o, r, _)| o == "lay" && *r == TakeResult::Applied),
        "{seen:?}"
    );
    // A reformat that ALSO carries a feed format (a routed source would be
    // re-keyed at it): a layout must ignore it.
    let feed_format = crate::routing_aux::AuxFormat::new(
        8,
        16,
        multiview_config::OutputFit::new(
            multiview_config::OutputFitMode::Cover,
            multiview_config::Anchor::Center,
        ),
    );
    x.h.try_reformat(Reformat {
        operation_id: "rf".to_owned(),
        output_index: 0,
        settings: ReformatSettings {
            codec_name: "mpeg2video".to_owned(),
            width: 8,
            height: 16,
            bit_rate: 1_000_000,
            base_format: Some(feed_format),
        },
        feed_format: Some(feed_format),
        principal: "p".to_owned(),
    })
    .unwrap();
    let until = t + REFORMAT_DEADLINE_TICKS;
    while t < until
        && !seen
            .iter()
            .any(|(o, r, _)| o == "rf" && *r == TakeResult::ResetApplied)
    {
        publish(&mut x, t);
        x.tick(t);
        t += 1;
        seen.extend(x.results());
    }
    assert!(
        seen.iter()
            .any(|(o, r, _)| o == "rf" && *r == TakeResult::ResetApplied),
        "{seen:?}"
    );
    let key = x.d.binding_video_key(0).unwrap();
    assert_eq!(
        x.r.cfg.base_keys,
        vec![key],
        "the layout key is the base key"
    );
    let (bus, format, _, _) =
        x.r.dynamic_keys()
            .into_iter()
            .find(|(_, _, _, k)| *k == key)
            .expect("the reset key is live");
    assert_eq!(bus, layout, "the reset key reads the layout");
    assert_eq!(
        format, None,
        "a layout is composed at the canvas, never per format"
    );
    let (opened_bus, opened) = x.opens.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        opened_bus, layout,
        "the reformat opener sees the layout bus"
    );
    assert_eq!(opened.map(|s| s.base_format), Some(Some(feed_format)));
    assert_eq!(x.r.bus_of_key(key), Some(layout));
}

/// A layout taken onto output 1, ticked until applied. Returns the tick.
fn on_layout(x: &mut Harness, bus: &PictureBus) -> u64 {
    let mut t = 0;
    x.tick_layouts(t, std::slice::from_ref(bus));
    x.h.try_take(take("one", 1, bus.clone())).unwrap();
    while !x
        .outcomes
        .try_iter()
        .any(|o| o.outcome == TakeResult::Applied)
    {
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(bus));
        assert!(t < 60);
    }
    t
}

fn return_authority() -> (
    multiview_control::auth::ApiKeyStore,
    multiview_control::auth::KeyEpoch,
) {
    use multiview_control::auth::{ApiKeyStore, Principal, Role};
    let mut keys = ApiKeyStore::new(b"test");
    let op = Principal {
        key_id: "op".into(),
        role: Role::Operator,
        scoped_object_ids: None,
        scoped_output_ids: None,
        scoped_discovery_domains: None,
    };
    keys.register("op", "test", op.clone());
    let epoch = keys.epoch_for(&op).unwrap();
    (keys, epoch)
}

#[test]
fn formatted_headroom_requires_fresh_contiguous_fast_work_on_this_landing() {
    use std::time::{Duration, Instant};
    let meter = Arc::new(FormattedMeter::default());
    let tap = FormattedTap::new(&meter);
    let start = Instant::now();
    let frame = Duration::from_nanos(33_366_666);
    let half = Duration::from_nanos(16_683_333);
    let stamp = |tick: u32| start + frame * tick;
    let record = |tick: u32, elapsed| {
        meter
            .headroom
            .finish(u64::from(tick), 1001, 30000, elapsed, stamp(tick));
    };
    assert!(!tap.has_headroom(0, start));
    for t in 0..119 {
        record(t, half);
    }
    assert!(!tap.has_headroom(0, stamp(118)));
    record(119, half);
    assert!(tap.has_headroom(0, stamp(121)));
    assert!(
        !tap.has_headroom(1, stamp(121)),
        "previous landing does not count"
    );
    assert!(!tap.has_headroom(0, stamp(123)), "stalled worker");
    record(120, half + Duration::from_nanos(1));
    assert!(!tap.has_headroom(0, stamp(120)));
    for t in 121..241 {
        record(t, half);
    }
    assert!(tap.has_headroom(121, stamp(240)));
    record(242, half);
    assert!(!tap.has_headroom(0, stamp(242)), "missing tick");
    for t in 243..363 {
        record(t, half);
    }
    meter.headroom.finish(363, 1, 0, Duration::ZERO, stamp(363));
    assert!(!tap.has_headroom(0, stamp(363)));
    drop(meter);
    assert!(!tap.has_headroom(0, stamp(362)));
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "exercise cancellation and acceptance against the same live wall fixture"
)]
fn formatted_control_offer_is_bound_to_the_reviewed_run_wall_and_history_cost() {
    use multiview_control::output_routing::{OutputRouting, ReturnRequest};
    let mut x = harness(2, 6, None);
    let meter = Arc::new(FormattedMeter::default());
    x.r.add_base_tap(FormattedTap::new(&meter));
    let PictureBus::Layout(mut wall) = layout_bus("wall") else {
        panic!()
    };
    let body = Arc::get_mut(&mut wall.body).unwrap();
    body.layout.cells[0].source = None;
    body.cell_indices.insert("empty".into(), 0);
    let bus = PictureBus::Layout(wall.clone());
    let t = on_layout(&mut x, &bus);
    x.r.outputs[0].bus = PictureBus::Source("cam".into());
    x.r.publish_snapshot_at(t);
    let outputs = ["feed", "screen"].map(|id| RunOutput {
        id: Some(id.into()),
        settings: 0,
        feed_format: None,
        base_format: None,
        routable: true,
        program_audio: true,
        audio_capability: multiview_config::OutputAudioCapability::new(
            multiview_config::TrackDelivery::None,
            multiview_config::TrackCapacity::AtMost(0),
        ),
        codec_name: String::new(),
    });
    let slot = output_routing_slot();
    let handle = Arc::new(
        x.h.clone()
            .with_outputs(outputs.into())
            .with_pictures(PlanPictures {
                stores: Arc::new(|_| None),
                canvas: crate::routing_aux::AuxCanvas {
                    width: 16,
                    height: 16,
                    color: CanvasColor::default().output_tag(),
                },
                preview_selection: None,
            }),
    );
    slot.store(Some(handle.clone()));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(slot.clone());
    let req = ReturnRequest {
        upstream: "feed".into(),
        destination: "screen".into(),
        layout: "wall".into(),
        source: "cam".into(),
        cell: "empty".into(),
        delay: 2,
        duration: 30,
    };
    assert!(adapter.plan_return(req.clone()).is_none());
    meter.record(&BakedTick {
        tick: t,
        canvas: Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap()),
    });
    for invalid in [
        ReturnRequest {
            source: "other".into(),
            ..req.clone()
        },
        ReturnRequest {
            cell: "missing".into(),
            ..req.clone()
        },
        ReturnRequest {
            delay: 0,
            ..req.clone()
        },
        ReturnRequest {
            duration: 3,
            ..req.clone()
        },
    ] {
        assert!(adapter.plan_return(invalid).is_none());
    }
    let offer = adapter.plan_return(req.clone()).unwrap();
    assert!(Arc::ptr_eq(&offer.wall().0, &wall.body));
    assert_eq!(offer.bytes(), 64 * 32 * 3 / 2 * 4);
    assert_eq!(offer.end(), t + 30);
    assert_eq!(offer.sample().tick, t);
    let prior = offer.landing();
    assert_eq!(adapter.plan_return(req.clone()).unwrap().landing(), prior);
    // The same-wall take path refreshes the feed slot even when neither
    // landing tick nor any serialized layout value changes.
    let replacement = LayoutRef::new(Arc::new((*wall.body).clone()));
    assert!(x.r.refresh_layout_body(&replacement, t));
    x.r.publish_snapshot_at(t);
    let fresh = adapter.plan_return(req.clone()).unwrap();
    assert_ne!(fresh.landing(), prior);
    assert_eq!(fresh.wall().0.revision, offer.wall().0.revision);
    let bus = PictureBus::Layout(replacement);
    slot.store(None);
    let (_keys, epoch) = return_authority();
    assert!(offer.enqueue(epoch.clone()).is_none());
    slot.store(Some(handle));
    let cancelled = adapter
        .plan_return(req.clone())
        .unwrap()
        .enqueue(epoch.clone())
        .unwrap();
    assert_eq!(cancelled.close_before_release(), None);
    // Simulate a paused registry between sampling final status and dropping
    // its lease. The clock must not accept the queued command in this gap.
    x.r.drain_return(t + 1);
    assert_eq!(cancelled.applied_tick(), None);
    assert!(cancelled.finished());
    drop(cancelled);
    let lease = adapter.plan_return(req).unwrap().enqueue(epoch).unwrap();
    x.tick_layouts(t + 1, std::slice::from_ref(&bus));
    assert_eq!(lease.applied_tick(), Some(t + 1));
    assert!(!lease.finished());
    slot.store(None);
    assert!(lease.finished());
    assert_eq!(lease.close_before_release(), Some(t + 1));
    drop(lease);
    x.tick_layouts(t + 2, std::slice::from_ref(&bus));
    assert!(x.h.snapshot().outputs[1].cells.layout.is_some());
}

#[test]
fn formatted_return_swaps_only_the_reviewed_wall_at_a_tick_boundary() {
    use multiview_compositor::pipeline::history::PictureFormat;
    let mut x = harness(2, 6, None);
    let meter = Arc::new(FormattedMeter::default());
    x.r.add_base_tap(FormattedTap::new(&meter));
    let PictureBus::Layout(mut wall) = layout_bus("return") else {
        panic!()
    };
    let body = Arc::get_mut(&mut wall.body).unwrap();
    body.layout.cells[0].source = None;
    body.cell_indices.insert("empty".into(), 0);
    let bus = PictureBus::Layout(wall.clone());
    let t = on_layout(&mut x, &bus);
    x.r.outputs[0].bus = PictureBus::Source("cam".into());
    x.r.publish_snapshot_at(t);
    let reviewed = x.h.snapshot();
    let old = x.r.slot(&bus).unwrap();
    let img = Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap());
    let (keys, epoch) = return_authority();
    let request = || FormattedReturn {
        epoch: epoch.clone(),
        upstream: 0,
        source: "cam",
        destination: 1,
        layout: "return",
        cell: "empty",
        format: PictureFormat {
            width: 64,
            height: 32,
            color: img.color(),
            alpha: false,
        },
        delay: 2,
        budget: usize::MAX,
        window: t..t + 100,
    };
    let lease = x.h.try_formatted_return(&reviewed, request()).unwrap();
    assert!(x.h.try_formatted_return(&reviewed, request()).is_none());
    assert!(Arc::ptr_eq(&old, &x.r.slot(&bus).unwrap()));
    x.tick_layouts(t + 1, std::slice::from_ref(&bus));
    assert_eq!(lease.applied_tick(), Some(t + 1));
    assert!(!Arc::ptr_eq(&old, &x.r.slot(&bus).unwrap()));
    assert!(x.h.snapshot().outputs[1].cells.layout.is_none());
    let stale = x.h.try_formatted_return(&reviewed, request()).unwrap();
    x.tick_layouts(t + 2, std::slice::from_ref(&bus));
    assert_eq!(stale.applied_tick(), None);
    assert!(stale.rejected());
    assert!(stale.finished());
    let PictureBus::Layout(active) = &x.r.outputs[1].bus else {
        panic!()
    };
    for tick in t..=t + 2 {
        meter.record(&BakedTick {
            tick,
            canvas: img.clone(),
        });
        assert_eq!(
            active.delayed_picture(0, tick + 2, &[]).is_some(),
            tick == t + 2
        );
    }
    drop(lease);
    assert!(active.delayed_picture(0, t + 4, &[]).is_none());
    let restored = |x: &Harness| {
        x.h.snapshot().outputs[1]
            .cells
            .layout
            .as_ref()
            .is_some_and(|body| Arc::ptr_eq(&body.0, &wall.body))
    };
    x.tick_layouts(t + 3, std::slice::from_ref(&bus));
    assert!(
        restored(&x),
        "revocation must restore the original wall proof"
    );
    let short =
        x.h.try_formatted_return(
            &x.h.snapshot(),
            FormattedReturn {
                window: t..t + 8,
                ..request()
            },
        )
        .unwrap();
    for i in 4..=8 {
        x.tick_layouts(t + i, std::slice::from_ref(&bus));
        assert_eq!(restored(&x), i == 8, "expiry at {i}");
        assert_eq!(short.finished(), i == 8);
    }
    assert_eq!(short.applied_tick(), Some(t + 4));
    let replacement =
        x.h.try_formatted_return(&x.h.snapshot(), request())
            .unwrap();
    x.tick_layouts(t + 9, std::slice::from_ref(&bus));
    assert_eq!(replacement.applied_tick(), Some(t + 9));
    x.r.outputs[0].bus = PictureBus::Source("new-owner".into());
    x.tick_layouts(t + 10, std::slice::from_ref(&bus));
    assert!(restored(&x), "upstream change must retire the return");
    assert!(replacement.finished());
    check_return_supersession(&mut x, request(), &wall, t);
    check_return_revocation(&mut x, request(), &bus, t, &meter, &keys);
}

fn check_return_revocation(
    x: &mut Harness,
    request: FormattedReturn<'_>,
    bus: &PictureBus,
    t: u64,
    meter: &FormattedMeter,
    keys: &multiview_control::auth::ApiKeyStore,
) {
    let PictureBus::Layout(wall) = bus else {
        panic!()
    };
    assert!(x.r.refresh_layout_body(wall, t + 13));
    x.r.publish_snapshot_at(t + 13);
    let lease = x.h.try_formatted_return(&x.h.snapshot(), request).unwrap();
    x.tick_layouts(t + 14, std::slice::from_ref(bus));
    assert_eq!(lease.applied_tick(), Some(t + 14));
    let PictureBus::Layout(active) = &x.r.outputs[1].bus else {
        panic!()
    };
    meter.record(&BakedTick {
        tick: t + 15,
        canvas: Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap()),
    });
    assert!(active.delayed_picture(0, t + 17, &[]).is_some());
    assert!(keys.revoke("op"));
    assert!(
        active.delayed_picture(0, t + 17, &[]).is_none(),
        "no polling interval for revoked samples"
    );
    x.tick_layouts(t + 15, std::slice::from_ref(bus));
    assert!(lease.finished());
}

fn check_return_supersession(
    x: &mut Harness,
    request: FormattedReturn<'_>,
    wall: &LayoutRef,
    t: u64,
) {
    let bus = PictureBus::Layout(wall.clone());
    x.r.outputs[0].bus = PictureBus::Source("cam".into());
    x.r.publish_snapshot_at(t + 10);
    let last = x.h.try_formatted_return(&x.h.snapshot(), request).unwrap();
    x.tick_layouts(t + 11, std::slice::from_ref(&bus));
    assert_eq!(last.applied_tick(), Some(t + 11));
    let mut edited = (*wall.body).clone();
    edited.layout.cells[0].source = Some("edited".into());
    let edited = LayoutRef::new(Arc::new(edited));
    assert!(x.r.refresh_layout_body(&edited, t + 12));
    x.tick_layouts(t + 12, std::slice::from_ref(&bus));
    assert!(last.finished());
    assert!(
        Arc::ptr_eq(
            &x.h.snapshot().outputs[1].cells.layout.as_ref().unwrap().0,
            &edited.body
        ),
        "same-revision replacement must survive retirement"
    );
}

#[test]
fn formatted_edit_waits_for_new_body_not_queued_or_held_submissions() {
    use multiview_compositor::pipeline::history::PictureFormat;
    let mut x = harness(2, 6, None);
    let first = layout_bus("L1");
    let t = on_layout(&mut x, &first);
    let previous = x.r.slot(&first).unwrap();
    let meter = Arc::new(FormattedMeter::default());
    x.r.dynamic[0].formatted = FormattedTap::new(&meter);
    let PictureBus::Layout(edit) = layout_bus("L1") else {
        panic!("layout fixture")
    };
    assert!(x.r.refresh_layout_body(&edit, t + 1));
    x.r.publish_snapshot_at(t + 1);
    let snapshot = x.h.snapshot();
    let tap = &snapshot.outputs[1].formatted;
    let image = Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap());
    let format = PictureFormat {
        width: 64,
        height: 32,
        color: image.color(),
        alpha: false,
    };
    let delayed = tap.subscribe_delay(format, 2, usize::MAX).unwrap();
    let record = |tick| {
        meter.record(&BakedTick {
            tick,
            canvas: image.clone(),
        });
    };
    let queued = tap.request_picture().unwrap();
    record(t);
    assert!(queued.picture().is_none());
    drop(queued);
    // The old compositor finishes late, after the edit. The encoder may
    // legitimately continue airing its previous image while the new one primes.
    previous
        .latest
        .store(Some(Arc::new(crate::routing_aux::AuxFrame {
            tick: t + 1,
            generation: 1,
            frame: canvas(),
        })));
    x.tick(t + 1);
    record(t + 1);
    assert!(delayed.at(t + 3).is_none());
    x.tick_layouts(t + 2, &[first]);
    let fresh = tap.request_picture().unwrap();
    record(t + 2);
    assert!(fresh.picture().is_some());
    assert!(delayed.at(t + 4).is_some());
    assert!(
        delayed.at(t + 3).is_none(),
        "opening the fence never admits the preceding hold"
    );
}

#[test]
fn live_layout_edit_retires_formatted_readers_without_changing_worker_or_take() {
    use multiview_compositor::pipeline::history::PictureFormat;
    let mut x = harness(2, 6, None);
    let first = layout_bus("L1");
    let t = on_layout(&mut x, &first);
    let meter = Arc::new(FormattedMeter::default());
    x.r.dynamic[0].formatted = FormattedTap::new(&meter);
    x.r.publish_snapshot();
    let old = x.h.snapshot();
    let tap = &old.outputs[1].formatted;
    let image = Arc::new(Nv12Image::color_bars(64, 32, CanvasColor::default()).unwrap());
    let format = PictureFormat {
        width: 64,
        height: 32,
        color: image.color(),
        alpha: false,
    };
    let subscribe = |tap: &FormattedTap| tap.subscribe_delay(format, 2, usize::MAX);
    let delayed = subscribe(tap).unwrap();
    let one = tap.request_picture().unwrap();
    meter.record(&BakedTick {
        tick: t,
        canvas: image,
    });
    assert!(one.picture().is_some());
    assert!(delayed.at(t + 2).is_some());
    let PictureBus::Layout(original) = first else {
        panic!("layout fixture")
    };
    let PictureBus::Layout(mut edit) = layout_bus("L1") else {
        panic!("layout fixture")
    };
    Arc::get_mut(&mut edit.body).unwrap().revision = original.body.revision;
    assert!(x.r.refresh_layout_body(&edit, t + 1));
    x.r.publish_snapshot_at(t + 1);
    let current = x.h.snapshot();
    let new = &current.outputs[1].formatted;
    assert_eq!(old.outputs[1].since_tick, current.outputs[1].since_tick);
    assert!(new.0.ptr_eq(&tap.0));
    assert!(one.picture().is_none());
    assert!(delayed.at(t + 2).is_none());
    assert!(subscribe(tap).is_none());
    assert!(
        subscribe(new).is_none(),
        "never inherit previous body history"
    );
    drop(delayed);
    assert!(subscribe(new).unwrap().at(t + 2).is_none());
    assert!(x.r.refresh_layout_body(&original, t + 2));
    x.r.publish_snapshot_at(t + 2);
    assert!(
        one.picture().is_none(),
        "restoring the exact body cannot revive a retired handle"
    );
}

/// PR 2 (#306): an edit of a stored layout reaches the routed canvas live,
/// with no take: the body swaps, the output stays on the layout, an IDR is
/// requested, the decoders' aux sizing follows the new cells, and no take
/// outcome is emitted.
#[test]
fn a_live_layout_edit_swaps_the_body_without_a_take() {
    let mut x = harness(2, 6, None);
    let sizing = crate::display_size::aux_sizing_slot();
    x.r.aux.sizing = Some(Arc::clone(&sizing));
    let first = layout_bus("L1");
    let mut t = on_layout(&mut x, &first);
    assert_eq!(sizing.load().len(), 1, "the routed cell sizes its decode");
    for _ in 0..FORCE_FLOOR_TICKS {
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(&first));
    }
    let edited = layout_bus("L1");
    let PictureBus::Layout(new) = &edited else {
        panic!("a layout bus");
    };
    x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(new.clone()))
        .unwrap();
    t += 1;
    x.tick_layouts(t, std::slice::from_ref(&edited));
    let body =
        x.r.aux
            .feeds
            .load()
            .iter()
            .find_map(|f| match &f.bus {
                PictureBus::Layout(l) => Some(Arc::clone(&l.body)),
                _ => None,
            })
            .expect("the layout still composes");
    assert!(Arc::ptr_eq(&body, &new.body), "the edit is live");
    assert_eq!(
        *sizing.load(),
        new.body.layout.cells,
        "the decoders size for the edited cells"
    );
    assert_eq!(
        x.r.last_forced.get(&x.r.dynamic[0].key).copied(),
        Some(t + 1),
        "an IDR is requested on the layout's encoder"
    );
    assert!(
        x.outcomes.try_iter().next().is_none(),
        "a live edit is not a take"
    );
    assert_eq!(x.h.snapshot().outputs[1].bus, "aux:L1");
    // An edit of a layout nothing routes is a no-op.
    let PictureBus::Layout(other) = layout_bus("Other") else {
        panic!("a layout bus");
    };
    x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(other))
        .unwrap();
    t += 1;
    x.tick_layouts(t, std::slice::from_ref(&edited));
    assert_eq!(x.h.snapshot().aux_canvases, vec!["aux:L1".to_owned()]);
}

/// PR 2 (#306): a deleted (or no longer routable) layout moves every output
/// on it back to Program at a RAP, refuses a take still priming onto it, and
/// frees its canvas and its aux sizing.
#[test]
fn a_deleted_layout_falls_its_outputs_back_to_program() {
    let mut x = harness(3, 6, None);
    let sizing = crate::display_size::aux_sizing_slot();
    x.r.aux.sizing = Some(Arc::clone(&sizing));
    let l1 = layout_bus("L1");
    let mut t = on_layout(&mut x, &l1);
    // A second output starts a take onto L1 but has not landed yet: the
    // canvas is not published this tick, so it stays priming.
    x.h.try_take(take("two", 2, l1.clone())).unwrap();
    t += 1;
    x.tick(t);
    x.h.try_layout_change(crate::output_routing::LayoutChange::Removed {
        id: "L1".to_owned(),
        revision: crate::output_routing::next_layout_revision(),
    })
    .unwrap();
    t += 1;
    x.tick(t);
    let mut results = x.results();
    results.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(
        results,
        vec![
            TakeResult::Fallback(FallbackReason::AuxFailed),
            TakeResult::Refused(RefuseReason::Unroutable),
        ],
    );
    for _ in 0..10 {
        t += 1;
        x.tick(t);
    }
    assert_eq!(x.d.binding_video_key(1), Some(0), "back on Program");
    assert_eq!(x.h.snapshot().outputs[1].bus, "program");
    // Its encoder lingers like any unused key, then closes: the canvas and
    // its aux sizing go with it.
    for _ in 0..LINGER_TICKS + 5 {
        t += 1;
        x.tick(t);
    }
    assert_eq!(x.h.snapshot().aux_canvases, Vec::<String>::new());
    assert_eq!(sizing.load().len(), 0, "no routed cells left to size for");
    assert_eq!(
        x.windows_of(0).len(),
        usize::try_from(t).unwrap(),
        "Program never missed a window"
    );
}

/// #745: an aux thread that needs more than one tick per pass (it still
/// composes the picture the output just left, whose encoder lingers) publishes
/// late, but it does publish. Such a layout is late, not absent: the take
/// applies. A canvas that stopped publishing is still refused.
#[test]
fn a_take_of_a_late_but_composing_layout_applies() {
    for (stops, want) in [
        (false, TakeResult::Applied),
        (true, TakeResult::Refused(RefuseReason::FeedNotFresh)),
    ] {
        let mut x = harness(2, 6, None);
        let l1 = layout_bus("L1");
        x.tick(0);
        x.h.try_take(take("late", 1, l1.clone())).unwrap();
        x.tick(1);
        let mut outcome = None;
        for t in 2..TAKE_PRIME_DEADLINE_TICKS + 40 {
            // A pass takes 2 ticks, so its picture is 2 to 3 ticks old when
            // the router sees it. The stopped canvas shows tick 4 for ever,
            // seen first when it is over the limit.
            let from = if stops { 5 + TAKE_FRESH_LAG_TICKS } else { 8 };
            if t >= from && t % 2 == 0 {
                if let Some(slot) = x.r.slot(&l1) {
                    slot.latest
                        .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                            tick: if stops { 4 } else { t - 2 },
                            generation: 1,
                            frame: canvas(),
                        })));
                }
            }
            x.tick(t);
            if let Some(o) = x.outcomes.try_iter().next() {
                outcome = Some(o.outcome);
                break;
            }
        }
        assert_eq!(outcome, Some(want), "stops: {stops}");
    }
}

/// #745: an aux thread that stopped (wedged) is refused also when its last
/// picture is recent: only a picture of a tick since the take began counts.
#[test]
fn a_take_of_a_layout_that_just_froze_is_refused() {
    for age in [2, 5, 10] {
        let mut x = harness(3, 6, None);
        let l1 = layout_bus("L1");
        let mut t = on_layout(&mut x, &l1);
        for _ in 1..age {
            t += 1;
            x.tick(t);
        }
        x.h.try_take(take("frozen", 2, l1.clone())).unwrap();
        for _ in 0..=TAKE_PRIME_DEADLINE_TICKS + 1 {
            t += 1;
            x.tick(t);
        }
        assert_eq!(
            x.results(),
            vec![TakeResult::Refused(RefuseReason::FeedNotFresh)],
            "age {age}"
        );
        assert_eq!(x.d.binding_video_key(2), Some(0), "stays on Program");
    }
}

/// #745: the aux thread skips ticks, the outputs never do. A layout published
/// only every third tick still gives its output one window per tick, before,
/// across and after the move, and Program is untouched.
#[test]
fn a_layout_composed_every_third_tick_gives_one_window_per_tick() {
    let mut x = harness(2, 6, None);
    let l1 = layout_bus("L1");
    x.tick(0);
    x.h.try_take(take("late", 1, l1.clone())).unwrap();
    let last = 60;
    for t in 1..=last {
        if t % 3 == 0 {
            if let Some(slot) = x.r.slot(&l1) {
                slot.latest
                    .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                        tick: t - 2,
                        generation: 1,
                        frame: canvas(),
                    })));
            }
        }
        x.tick(t);
    }
    assert_eq!(x.results(), vec![TakeResult::Applied]);
    let pts: Vec<i64> = x
        .windows_of(1)
        .iter()
        .filter_map(|w| w.first().map(|p| p.0))
        .collect();
    assert!(pts.len() > 50, "{pts:?}");
    assert!(pts.windows(2).all(|w| w[1] == w[0] + 1), "{pts:?}");
    program_is_contiguous(&x, last);
}

/// #745: a refused take drops its feed. The next take of the same layout starts
/// with an empty slot: a picture of the dropped feed, however recent, and one
/// that a slow pass still publishes there, never count for it.
#[test]
fn a_retake_never_sees_a_picture_from_before_the_feed_was_released() {
    let mut x = harness(2, 6, None);
    let l1 = layout_bus("L1");
    x.tick(0);
    x.h.try_take(take("first", 1, l1.clone())).unwrap();
    x.tick(1);
    let old = x.r.slot(&l1).unwrap();
    let mut t = 1;
    while x.r.slot(&l1).is_some() {
        t += 1;
        x.tick(t);
        assert!(t < TAKE_PRIME_DEADLINE_TICKS + 10);
    }
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::FeedNotFresh)]
    );
    x.h.try_take(take("again", 1, l1.clone())).unwrap();
    for _ in 0..=TAKE_PRIME_DEADLINE_TICKS {
        t += 1;
        old.latest
            .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                tick: t,
                generation: 1,
                frame: canvas(),
            })));
        x.tick(t);
    }
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::FeedNotFresh)]
    );
}

/// #745: a layout that no output shows or takes is not composed during its
/// linger, but its encoder stays open. A take of it composes it again and
/// adopts that encoder: no open, no gap, and never the picture from before.
#[test]
fn a_lingering_layout_is_not_composed_until_it_is_taken_again() {
    let mut x = harness(2, 6, None);
    let l1 = layout_bus("L1");
    let composed = |x: &Harness| !x.r.aux.feeds.load().is_empty();
    let mut t = on_layout(&mut x, &l1);
    assert!(composed(&x));
    let before = x.r.slot(&l1).unwrap();
    x.h.try_take(take("back", 1, PictureBus::Program)).unwrap();
    while x.r.dynamic[0].linger_deadline.is_none() {
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(&l1));
        assert!(t < 120);
    }
    assert_eq!(x.results(), vec![TakeResult::Applied]);
    assert!(!composed(&x) && !x.r.aux.active.load(Ordering::Acquire));
    // Longer than the fallback limit: an idle feed is not a failed one.
    for _ in 0..FALLBACK_AFTER_TICKS + 10 {
        t += 1;
        x.tick(t);
        assert!(!composed(&x));
    }
    assert_eq!(x.h.snapshot().dynamic_encoders_live, 1, "still open");
    // A pass that was running when the feed went idle publishes late.
    before
        .latest
        .store(Some(Arc::new(crate::routing_aux::AuxFrame {
            tick: t,
            generation: 1,
            frame: canvas(),
        })));
    x.h.try_take(take("again", 1, l1.clone())).unwrap();
    for _ in 0..5 {
        t += 1;
        x.tick(t);
        assert!(composed(&x), "composed again at once");
    }
    assert!(x.results().is_empty(), "waits for a new picture");
    for _ in 0..20 {
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(&l1));
    }
    assert_eq!(x.results(), vec![TakeResult::Applied]);
    assert_eq!(x.d.video_key_count(), 2, "+0 encoders");
    let pts: Vec<i64> = x
        .windows_of(1)
        .iter()
        .filter_map(|w| w.first().map(|p| p.0))
        .collect();
    assert!(pts.windows(2).all(|w| w[1] == w[0] + 1), "{pts:?}");
    program_is_contiguous(&x, t);
}

/// A live encoder whose submitted pictures can be read back (a formatted tap).
struct TapEnc {
    inner: FakeEnc,
    meter: Arc<FormattedMeter>,
}

impl VideoEncodeWorker for TapEnc {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        self.meter.record(&item);
        self.inner.encode(item)
    }
    fn reorder_bound(&self) -> ReorderBound {
        self.inner.reorder_bound()
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        self.inner.finish()
    }
    fn force_keyframe(&mut self) {
        self.inner.force_keyframe();
    }
}

impl LiveEncoder for TapEnc {
    fn formatted_tap(&self) -> FormattedTap {
        FormattedTap::new(&self.meter)
    }
    fn start_at(&mut self, t0: u64) {
        self.inner.start_at(t0);
    }
    fn time_base(&self) -> Rational {
        self.inner.time_base()
    }
    fn move_gate(&self) -> MoveGate {
        self.inner.move_gate()
    }
}

/// #745: an idle feed starves no delayed reader. A reader is bound to the
/// output it was opened on: when that output leaves the encoder, the return
/// cell is retired and the reader gives nothing, before the feed goes idle.
#[test]
fn no_formatted_reader_outlives_the_output_that_left_its_encoder() {
    use multiview_compositor::pipeline::history::PictureFormat;
    let open: OpenFn = Box::new(|_| {
        let enc: Box<dyn LiveEncoder> = Box::new(TapEnc {
            inner: FakeEnc {
                forced: false,
                encoded: Arc::default(),
            },
            meter: Arc::default(),
        });
        Ok(enc)
    });
    let mut x = harness(2, 6, Some(open));
    let PictureBus::Layout(mut wall) = layout_bus("wall") else {
        panic!("layout fixture")
    };
    let body = Arc::get_mut(&mut wall.body).unwrap();
    body.layout.cells[0].source = None;
    body.cell_indices.insert("empty".into(), 0);
    let bus = PictureBus::Layout(wall);
    let mut t = on_layout(&mut x, &bus);
    x.h.try_take(take("cam", 0, src())).unwrap();
    let mut run = |x: &mut Harness, ticks: u64| {
        for _ in 0..ticks {
            t += 1;
            x.tick_layouts(t, std::slice::from_ref(&bus));
        }
        t
    };
    let now = run(&mut x, 40);
    assert_eq!(x.results(), vec![TakeResult::Applied]);
    let (_keys, epoch) = return_authority();
    let format = PictureFormat {
        width: 16,
        height: 16,
        color: CanvasColor::default().output_tag(),
        alpha: false,
    };
    let reviewed = x.h.snapshot();
    let lease =
        x.h.try_formatted_return(
            &reviewed,
            FormattedReturn {
                epoch,
                upstream: 0,
                source: "cam",
                destination: 1,
                layout: "wall",
                cell: "empty",
                format,
                delay: 2,
                budget: usize::MAX,
                window: now..now + 1_000,
            },
        )
        .unwrap();
    let reader = reviewed.outputs[0]
        .formatted
        .subscribe_delay(format, 2, usize::MAX)
        .unwrap();
    let now = run(&mut x, 10);
    assert!(lease.applied_tick().is_some());
    let PictureBus::Layout(active) = x.r.outputs[1].bus.clone() else {
        panic!("layout fixture")
    };
    assert!(active.delayed_picture(0, now, &[]).is_some(), "on air");
    assert!(reader.at(now).is_some());
    x.h.try_take(take("away", 0, PictureBus::Program)).unwrap();
    let idle = |x: &Harness| x.r.health.get(&(src(), None)).is_some_and(|h| h.idle);
    for _ in 0..60 {
        let now = run(&mut x, 1);
        if idle(&x) {
            assert!(lease.finished(), "the return is retired first");
            for at in now..now + 3 {
                assert!(active.delayed_picture(0, at, &[]).is_none());
                assert!(reader.at(at).is_none(), "nothing to starve");
            }
        }
    }
    assert!(idle(&x), "the encoder lingers");
}

/// #745: a layout that reads its own history is composed during its linger too:
/// a pause would be a gap in it.
#[test]
fn a_lingering_layout_with_history_is_still_composed() {
    let mut x = harness(2, 6, None);
    let PictureBus::Layout(mut layout) = layout_bus("L1") else {
        panic!("layout fixture")
    };
    let body = Arc::make_mut(&mut layout.body);
    body.layout.cells = vec![multiview_core::layout::Cell::default()];
    body.cell_indices.insert("back".to_owned(), 0);
    let layout = layout
        .with_clean_feedback([("back", 1)], usize::MAX)
        .unwrap();
    let l1 = PictureBus::Layout(layout);
    let mut t = on_layout(&mut x, &l1);
    x.h.try_take(take("back", 1, PictureBus::Program)).unwrap();
    while x.r.dynamic[0].linger_deadline.is_none() {
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(&l1));
        assert!(t < 120);
    }
    assert_eq!(x.r.aux.feeds.load().len(), 1);
}

/// PR 2 (#306, §7): while the aux cadence is halved, a routed picture one
/// tick old is still fresh and a skipped tick is not a hold, so a layout
/// composed every second tick neither degrades nor falls back.
#[test]
fn a_halved_aux_cadence_neither_degrades_nor_falls_back() {
    let mut x = harness(2, 6, None);
    let l1 = layout_bus("L1");
    let mut t = on_layout(&mut x, &l1);
    x.r.aux.halved.store(true, Ordering::Relaxed);
    for _ in 0..FALLBACK_AFTER_TICKS * 2 {
        t += 1;
        if t % 2 == 0 {
            x.tick_layouts(t, std::slice::from_ref(&l1));
        } else {
            x.tick(t);
        }
        assert!(!x.h.snapshot().outputs[1].degraded, "tick {t}");
    }
    assert!(x.outcomes.try_iter().next().is_none(), "no fallback");
    assert_eq!(x.h.snapshot().outputs[1].bus, "aux:L1");
    assert!(x.h.snapshot().aux_halved);
}

/// #369 review (lens 1 #1/#2): a take queued with a body older than a later
/// edit or removal of its layout is refused, never adopted: it can neither
/// revert the edit nor air a deleted layout.
#[test]
fn a_take_carrying_a_stale_layout_body_is_refused() {
    let mut x = harness(3, 6, None);
    let old = layout_bus("L1");
    let mut t = on_layout(&mut x, &old);
    let edited = layout_bus("L1");
    let PictureBus::Layout(new) = &edited else {
        panic!("a layout bus");
    };
    x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(new.clone()))
        .unwrap();
    // Output 2's take was resolved before the edit (it carries `old`).
    x.h.try_take(take("stale", 2, old.clone())).unwrap();
    t += 1;
    x.tick_layouts(t, std::slice::from_ref(&edited));
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::Unroutable)]
    );
    let composing =
        x.r.aux
            .feeds
            .load()
            .iter()
            .find_map(|f| match &f.bus {
                PictureBus::Layout(l) => Some(Arc::clone(&l.body)),
                _ => None,
            })
            .unwrap();
    assert!(Arc::ptr_eq(&composing, &new.body), "the edit stands");
    // A removal, then a take queued with the pre-removal body: refused.
    x.h.try_layout_change(crate::output_routing::LayoutChange::Removed {
        id: "L1".to_owned(),
        revision: crate::output_routing::next_layout_revision(),
    })
    .unwrap();
    x.h.try_take(take("after-delete", 2, edited.clone()))
        .unwrap();
    t += 1;
    x.tick(t);
    let results = x.results();
    assert!(
        results.contains(&TakeResult::Refused(RefuseReason::Unroutable)),
        "{results:?}"
    );
    assert_eq!(
        x.d.binding_video_key(2),
        Some(0),
        "never on the deleted layout"
    );
    // A layout re-created later (a newer resolution) is not stale: it is
    // admitted (whatever its encoder then does).
    let PictureBus::Layout(recreated) = layout_bus("L1") else {
        panic!("a layout bus");
    };
    assert!(!x.r.layout_take_is_stale(&recreated));
    assert!(x.r.layout_take_is_stale(new));
}

/// #369 review (lens 1 #4, lens 3 #1): a halved cadence never hides a
/// stalled canvas: with no new picture, the layout still falls back.
#[test]
fn a_stalled_canvas_falls_back_even_while_halved() {
    let mut x = harness(2, 6, None);
    let l1 = layout_bus("L1");
    let mut t = on_layout(&mut x, &l1);
    x.r.aux.halved.store(true, Ordering::Relaxed);
    let mut fell = false;
    for _ in 0..FALLBACK_AFTER_TICKS + 10 {
        t += 1;
        x.tick(t); // nothing composes
        if x.results()
            .contains(&TakeResult::Fallback(FallbackReason::AuxFailed))
        {
            fell = true;
            break;
        }
    }
    assert!(fell, "a stalled canvas falls back while halved");
}

/// #369 review (lens 3 #3): a burst of changes is coalesced per layout,
/// newest revision first, and never loses the last one.
#[test]
fn layout_changes_coalesce_and_keep_the_newest() {
    let mut x = harness(2, 6, None);
    let first = layout_bus("L1");
    let mut t = on_layout(&mut x, &first);
    let mut last = None;
    for _ in 0..100 {
        let PictureBus::Layout(next) = layout_bus("L1") else {
            panic!("a layout bus");
        };
        x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(next.clone()))
            .unwrap();
        last = Some(next);
    }
    for i in 0..100 {
        x.h.try_layout_change(crate::output_routing::LayoutChange::Removed {
            id: format!("other-{i}"),
            revision: crate::output_routing::next_layout_revision(),
        })
        .unwrap();
    }
    // The inbox is bounded; the composing layout's change survives the
    // flood, and a tick applies at most LAYOUT_CHANGES_PER_TICK changes.
    let inbox = |x: &Harness| x.r.layout_changes.lock().unwrap().changes.len();
    assert!(inbox(&x) <= crate::output_routing::LAYOUT_INBOX);
    while inbox(&x) > 0 {
        let before = inbox(&x);
        t += 1;
        x.tick_layouts(t, std::slice::from_ref(&first));
        assert!(before - inbox(&x) <= crate::output_routing::LAYOUT_CHANGES_PER_TICK);
        assert!(before > inbox(&x), "the inbox drains");
    }
    let composing =
        x.r.aux
            .feeds
            .load()
            .iter()
            .find_map(|f| match &f.bus {
                PictureBus::Layout(l) => Some(Arc::clone(&l.body)),
                _ => None,
            })
            .unwrap();
    assert!(Arc::ptr_eq(&composing, &last.unwrap().body));
    assert!(x.r.layout_states.len() <= crate::output_routing::LAYOUT_STATES);
    // States were forgotten: a take older than any forgotten state, onto a
    // layout with no remembered state, fails closed; a newer one does not.
    assert!(x.r.layout_states_forgotten > 0);
    let mut old = crate::aux_layout::RoutedLayout::clone(&first_body(&first));
    old.id = "other-0".to_owned();
    old.revision = 1;
    assert!(x
        .r
        .layout_take_is_stale(&crate::routing_aux::LayoutRef::new(Arc::new(old))));
    let PictureBus::Layout(fresh) = layout_bus("other-0") else {
        panic!("a layout bus");
    };
    assert!(!x.r.layout_take_is_stale(&fresh));
}

fn first_body(bus: &PictureBus) -> Arc<crate::aux_layout::RoutedLayout> {
    let PictureBus::Layout(layout) = bus else {
        panic!("a layout bus");
    };
    Arc::clone(&layout.body)
}

/// A layout bus with `audio` on the test canvas (one cell of `cam`).
fn layout_bus_with_audio(id: &str, audio: multiview_config::LayoutAudio) -> PictureBus {
    let PictureBus::Layout(base) = layout_bus(id) else {
        panic!("a layout bus");
    };
    let mut body = crate::aux_layout::RoutedLayout::clone(&base.body);
    body.audio = audio;
    body.revision = crate::output_routing::next_layout_revision();
    PictureBus::Layout(crate::routing_aux::LayoutRef::new(Arc::new(body)))
}

impl AudioHarness {
    /// Publish every active layout slot for tick `t` (the aux thread's job).
    fn compose_layouts(&self, t: u64) {
        for feed in self.r.aux.feeds.load().iter() {
            if matches!(feed.bus, PictureBus::Layout(_)) {
                feed.slot
                    .latest
                    .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                        tick: t,
                        generation: 1,
                        frame: canvas(),
                    })));
            }
        }
    }
}

/// #369 review (lens 1): an output whose audio follows a routed layout
/// carries the layout's `audio` attribute, and a live edit of that attribute
/// is followed on air, also when the edit lands while the take's move is in
/// flight (the audio follows the body that landed).
#[test]
fn layout_audio_follows_live_edits_also_mid_move() {
    use multiview_config::LayoutAudio;
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(2, CADENCE, open);
    let silent = layout_bus_with_audio("L", LayoutAudio::None);
    let mut t = x.run(0, 3);
    x.h.try_take(OutputTake {
        audio: Some(AudioChoice::Follow),
        ..take("to-layout", 1, silent)
    })
    .unwrap();
    // Edit as soon as the take is moving (the move's audio followed `none`).
    let mut edited = false;
    for _ in 0..60 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
        let moving =
            x.r.outputs
                .get(1)
                .and_then(|o| o.pending.as_ref())
                .is_some_and(|p| matches!(p.phase, Phase::Moving(_)));
        if moving && !edited {
            let PictureBus::Layout(next) =
                layout_bus_with_audio("L", LayoutAudio::Source("bars".into()))
            else {
                panic!("a layout bus");
            };
            x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(next))
                .unwrap();
            edited = true;
        }
        if x.outcomes
            .try_iter()
            .any(|o| o.operation_id == "to-layout" && o.outcome == TakeResult::Applied)
        {
            break;
        }
    }
    assert!(edited, "the take reached its move");
    for _ in 0..40 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
    }
    let view = &x.h.snapshot().outputs[1];
    assert_eq!(view.bus, "aux:L");
    assert_eq!(view.audio, "src:bars", "the edited attribute is on air");
    // A later live edit to `none` is followed on air too.
    let PictureBus::Layout(silent_again) = layout_bus_with_audio("L", LayoutAudio::None) else {
        panic!("a layout bus");
    };
    x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(silent_again))
        .unwrap();
    for _ in 0..40 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
    }
    assert_eq!(x.h.snapshot().outputs[1].audio, "none");
}

/// #369 review round 3 (lens 1): an output on an edited layout whose pending
/// take to another bus is refused keeps the layout's picture AND its edited
/// audio attribute (not the audio captured before the edit).
#[test]
fn a_refused_move_off_an_edited_layout_follows_its_current_audio() {
    use multiview_config::LayoutAudio;
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(2, CADENCE, open);
    let mut t = x.run(0, 3);
    x.h.try_take(OutputTake {
        audio: Some(AudioChoice::Follow),
        ..take(
            "to-layout",
            1,
            layout_bus_with_audio("L", LayoutAudio::None),
        )
    })
    .unwrap();
    for _ in 0..60 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
        if x.outcomes
            .try_iter()
            .any(|o| o.operation_id == "to-layout" && o.outcome == TakeResult::Applied)
        {
            break;
        }
    }
    for _ in 0..20 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
    }
    assert_eq!(x.h.snapshot().outputs[1].audio, "none");
    // A take to a source that is never fresh: pending while the layout is
    // edited, then refused.
    x.h.try_take(take("nowhere", 1, PictureBus::Source("nowhere".to_owned())))
        .unwrap();
    x.compose_layouts(t);
    x.tick(t);
    t += 1;
    let PictureBus::Layout(edited) = layout_bus_with_audio("L", LayoutAudio::Source("bars".into()))
    else {
        panic!("a layout bus");
    };
    x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(edited))
        .unwrap();
    let mut refused = false;
    for _ in 0..TAKE_PRIME_DEADLINE_TICKS + 40 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
        refused |= x
            .outcomes
            .try_iter()
            .any(|o| o.operation_id == "nowhere" && matches!(o.outcome, TakeResult::Refused(_)));
    }
    assert!(refused);
    let view = &x.h.snapshot().outputs[1];
    assert_eq!(view.bus, "aux:L");
    assert_eq!(view.audio, "src:bars", "the edited attribute is on air");
}

/// #369 review round 4: beyond the per-tick budget, a change for a composing
/// layout is applied first, and a take older than a change still waiting in
/// the inbox is refused.
#[test]
fn deferred_layout_changes_still_gate_stale_takes_and_composing_goes_first() {
    let mut x = harness(3, 6, None);
    let first = layout_bus("L1");
    let mut t = on_layout(&mut x, &first);
    // A take for layout "Late", resolved before its deletion.
    let late = layout_bus("Late");
    // Many unrelated changes, then L1's edit and Late's removal (newest).
    for i in 0..20 {
        x.h.try_layout_change(crate::output_routing::LayoutChange::Removed {
            id: format!("other-{i}"),
            revision: crate::output_routing::next_layout_revision(),
        })
        .unwrap();
    }
    let PictureBus::Layout(edit) = layout_bus("L1") else {
        panic!("a layout bus");
    };
    x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(edit.clone()))
        .unwrap();
    x.h.try_layout_change(crate::output_routing::LayoutChange::Removed {
        id: "Late".to_owned(),
        revision: crate::output_routing::next_layout_revision(),
    })
    .unwrap();
    x.h.try_take(take("late", 2, late)).unwrap();
    t += 1;
    x.tick_layouts(t, std::slice::from_ref(&first));
    // The composing layout's edit went first.
    let composing = first_body(
        &x.r.aux
            .feeds
            .load()
            .iter()
            .find(|f| matches!(f.bus, PictureBus::Layout(_)))
            .unwrap()
            .bus,
    );
    assert!(Arc::ptr_eq(&composing, &edit.body));
    // Late's removal is still waiting, yet the stale take is refused.
    assert!(x
        .r
        .layout_changes
        .lock()
        .unwrap()
        .changes
        .contains_key("Late"));
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::Unroutable)]
    );
}

/// #369 review round 3 (lens 1): the audio of an output on an edited layout
/// whose pending move (already Moving) to another bus is superseded follows
/// the layout's current body.
#[test]
fn a_superseded_moving_take_off_an_edited_layout_follows_its_current_audio() {
    use multiview_config::LayoutAudio;
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(2, CADENCE, open);
    let mut t = x.run(0, 3);
    let silent = layout_bus_with_audio("L", LayoutAudio::None);
    x.h.try_take(OutputTake {
        audio: Some(AudioChoice::Follow),
        ..take("to-layout", 1, silent.clone())
    })
    .unwrap();
    for _ in 0..60 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
        if x.outcomes
            .try_iter()
            .any(|o| o.operation_id == "to-layout" && o.outcome == TakeResult::Applied)
        {
            break;
        }
    }
    for _ in 0..20 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
    }
    // A take to the source: wait until its move is in flight.
    x.h.try_take(take("to-src", 1, src())).unwrap();
    let mut moving = false;
    for _ in 0..OPEN_DEADLINE_TICKS {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
        if matches!(
            x.r.outputs[1].pending.as_ref().map(|p| p.phase),
            Some(Phase::Moving(_))
        ) {
            moving = true;
            break;
        }
    }
    assert!(moving, "the move is in flight");
    // Edit the layout's audio, then supersede the move by a re-take of the
    // layout (same body as now on air: no stale refusal, +0 move).
    let PictureBus::Layout(edited) = layout_bus_with_audio("L", LayoutAudio::Source("bars".into()))
    else {
        panic!("a layout bus");
    };
    x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(edited.clone()))
        .unwrap();
    x.h.try_take(take("back", 1, PictureBus::Layout(edited)))
        .unwrap();
    for _ in 0..40 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
    }
    let superseded: Vec<TakeResult> = x
        .outcomes
        .try_iter()
        .chain(x.others.drain(..))
        .filter(|o| o.operation_id == "to-src")
        .map(|o| o.outcome)
        .collect();
    assert_eq!(superseded, vec![TakeResult::Superseded]);
    let view = &x.h.snapshot().outputs[1];
    assert_eq!(view.bus, "aux:L");
    assert_eq!(view.audio, "src:bars", "the edited attribute is on air");
}

/// #369 review round 5 (lens 2): a forgotten change fails closed even when
/// the router remembers an OLDER state of the same layout.
#[test]
fn a_forgotten_change_fails_closed_over_an_older_known_state() {
    let mut x = harness(2, 6, None);
    let PictureBus::Layout(known) = layout_bus("L") else {
        panic!("a layout bus");
    };
    x.r.remember_state(crate::output_routing::LayoutChange::Edited(known.clone()));
    let PictureBus::Layout(take_body) = layout_bus("L") else {
        panic!("a layout bus");
    };
    assert!(!x.r.layout_take_is_stale(&take_body));
    // A newer removal of L was evicted before the router applied it.
    x.r.layout_states_forgotten = crate::output_routing::next_layout_revision();
    assert!(x.r.layout_take_is_stale(&take_body), "fails closed");
    let PictureBus::Layout(later) = layout_bus("L") else {
        panic!("a layout bus");
    };
    assert!(
        !x.r.layout_take_is_stale(&later),
        "a later resolution passes"
    );
}

/// #383 x B3: an output reformatted while on a routed layout keeps it as its
/// own (pinned) base key. That key must keep following the layout: a live
/// edit reaches it (an IDR on the reformat key, the edited body composes),
/// a halved aux cadence never degrades or fails it, and a DELETE of the
/// layout moves it off the layout (the canvas stops composing, the output
/// reads Program from its own base key, at the new format) — never a deleted
/// layout kept on air by a pinned key.
#[test]
#[allow(clippy::too_many_lines)] // One scenario: reset, back-off, edit, delete.
fn a_reformatted_layout_output_follows_edits_back_off_and_a_delete() {
    let mut x = reformat_harness(1, 6, OpenMode::Ok);
    let layout = layout_bus("L1");
    let publish = |x: &mut ReformatHarness, t: u64, bus: &PictureBus| {
        if let Some(slot) = x.r.slot(bus) {
            slot.latest
                .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                    tick: t,
                    generation: 1,
                    frame: canvas(),
                })));
        }
    };
    let mut t = 0;
    let mut seen: Vec<(String, TakeResult, u64)> = Vec::new();
    let until = |x: &mut ReformatHarness,
                 t: &mut u64,
                 seen: &mut Vec<(String, TakeResult, u64)>,
                 bus: &PictureBus,
                 op: &str,
                 want: &TakeResult| {
        let end = *t + REFORMAT_DEADLINE_TICKS;
        while *t < end && !seen.iter().any(|(o, r, _)| o == op && r == want) {
            publish(x, *t, bus);
            x.tick(*t);
            *t += 1;
            seen.extend(x.results());
        }
        assert!(
            seen.iter().any(|(o, r, _)| o == op && r == want),
            "{op}: {seen:?}"
        );
    };
    x.h.try_take(take("lay", 0, layout.clone())).unwrap();
    until(
        &mut x,
        &mut t,
        &mut seen,
        &layout,
        "lay",
        &TakeResult::Applied,
    );
    x.reformat("rf", 0);
    until(
        &mut x,
        &mut t,
        &mut seen,
        &layout,
        "rf",
        &TakeResult::ResetApplied,
    );
    let key = x.d.binding_video_key(0).unwrap();
    assert_eq!(x.r.cfg.base_keys, vec![key]);
    // Back-off: a halved cadence (the slot one tick old every other tick)
    // neither degrades nor fails the reformat key.
    x.halved.store(true, Ordering::Release);
    for _ in 0..40 {
        if t % 2 == 0 {
            publish(&mut x, t, &layout);
        }
        x.tick(t);
        t += 1;
        seen.extend(x.results());
    }
    x.halved.store(false, Ordering::Release);
    assert_eq!(
        x.d.binding_video_key(0),
        Some(key),
        "no fallback while halved"
    );
    assert!(!x.d.is_key_failed(key));
    assert!(!x.h.snapshot().outputs[0].degraded, "never degraded");
    // A live edit: the reformat key follows it at an IDR.
    for _ in 0..FORCE_FLOOR_TICKS {
        publish(&mut x, t, &layout);
        x.tick(t);
        t += 1;
    }
    let edited = layout_bus("L1");
    let PictureBus::Layout(new) = &edited else {
        panic!("a layout bus");
    };
    x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(new.clone()))
        .unwrap();
    publish(&mut x, t, &edited);
    x.tick(t);
    let composed =
        x.r.aux
            .feeds
            .load()
            .iter()
            .find_map(|f| match &f.bus {
                PictureBus::Layout(l) => Some(Arc::clone(&l.body)),
                _ => None,
            })
            .expect("the layout still composes");
    assert!(Arc::ptr_eq(&composed, &new.body), "the edit is live");
    assert_eq!(
        x.r.last_forced.get(&key).copied(),
        Some(t + 1),
        "an IDR on the reformat key"
    );
    t += 1;
    // Delete: the output leaves the layout; nothing composes it any more.
    x.h.try_layout_change(crate::output_routing::LayoutChange::Removed {
        id: "L1".to_owned(),
        revision: crate::output_routing::next_layout_revision(),
    })
    .unwrap();
    for _ in 0..20 {
        x.tick(t);
        t += 1;
        seen.extend(x.results());
    }
    assert_eq!(x.h.snapshot().outputs[0].bus, "program", "{seen:?}");
    // The reformat key (the pinned base) is re-keyed to Program at once; the
    // take's old layout key carries no output and lingers out like any
    // unused key (#383), after which nothing composes the deleted layout.
    assert_eq!(x.r.bus_of_key(key), Some(PictureBus::Program));
    for _ in 0..LINGER_TICKS + 5 {
        x.tick(t);
        t += 1;
    }
    assert!(
        x.r.aux
            .feeds
            .load()
            .iter()
            .all(|f| !matches!(f.bus, PictureBus::Layout(_))),
        "a deleted layout is never kept composing by a pinned key"
    );
    assert_eq!(
        x.d.binding_video_key(0),
        Some(key),
        "still its own base key"
    );
    assert_eq!(x.r.bus_of_key(key), Some(PictureBus::Program));
    let o0 = x.windows_of(0);
    assert!(o0.windows(2).all(|w| w[1] == w[0] + 1), "no gap: {o0:?}");
}

/// Slice F #345 part F2: a subtitle take through the control adapter
/// re-points the run's route table (published on the handle, keyed by
/// output config id) and the off-clock sampler uses the new source on the
/// very next tick: the old source's cue closes at T and the new one opens at
/// T. Between runs the adapter answers `Busy`; an output the run does not
/// sample (or a slot beyond its table) is `NotInRun` and changes nothing.
#[test]
fn a_subtitle_take_repoints_the_route_table_for_the_next_sampler_tick() {
    use crate::subtitle_slots::{subtitle_routes, CueResolver, SubtitleOutputSampler, SubtitleRun};
    use multiview_control::output_routing::{
        OutputRouting, SubtitleTakeError, SubtitleTakeRequest,
    };
    use multiview_output::hls::subtitle::subtitle_feed_with_capacity;
    let (_r, h, _aux) = router(
        1,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let routes = subtitle_routes(vec![Some("cam_a".to_owned()), None]);
    let tick = Arc::new(AtomicU64::new(0));
    let h = h
        .with_outputs(vec![RunOutput {
            id: Some("hls-1".into()),
            settings: 0,
            feed_format: None,
            base_format: None,
            routable: true,
            program_audio: true,
            audio_capability: multiview_config::OutputAudioCapability::new(
                multiview_config::TrackDelivery::None,
                multiview_config::TrackCapacity::AtMost(0),
            ),
            codec_name: String::new(),
        }])
        .with_subtitles(
            vec![("hls-1".to_owned(), Arc::clone(&routes))],
            Arc::clone(&tick),
        );
    let slot = output_routing_slot();
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let request = |output: &str, slots: Vec<(usize, Option<String>)>| SubtitleTakeRequest {
        operation_id: "op".to_owned(),
        output: output.to_owned(),
        slots,
        principal: "p".to_owned(),
    };
    // No run: Busy, and no live table.
    assert_eq!(
        adapter.try_take_subtitles(request("hls-1", vec![(0, None)])),
        Err(SubtitleTakeError::Busy)
    );
    assert_eq!(adapter.subtitle_routes("hls-1"), None);
    slot.store(Some(Arc::new(h)));
    let (feed, rx) = subtitle_feed_with_capacity(16);
    let resolve: CueResolver = Box::new(|id, _| match id {
        "cam_a" => Some(multiview_output::hls::bound_cue_lines(&["from a"])),
        "cam_b" => Some(multiview_output::hls::bound_cue_lines(&["from b"])),
        _ => None,
    });
    let mut run = SubtitleRun::new(
        vec![SubtitleOutputSampler::new(Arc::clone(&routes), feed, 2)],
        resolve,
        CADENCE,
    )
    .with_tick_cell(Arc::clone(&tick));
    run.tick(10);
    run.tick(11);
    assert_eq!(tick.load(Ordering::Acquire), 11);
    // The take: slot 0 → cam_b; the answer is the last finished tick (11),
    // and the next sampled tick (12 here) uses the new table.
    assert_eq!(
        adapter.try_take_subtitles(request("hls-1", vec![(0, Some("cam_b".to_owned()))])),
        Ok(11)
    );
    assert_eq!(
        adapter.subtitle_routes("hls-1"),
        Some(vec![Some("cam_b".to_owned()), None])
    );
    run.tick(12);
    let at = |t: i64| MediaTime::from_tick(t, CADENCE);
    let cues = rx.drain();
    assert_eq!(cues.len(), 3, "{cues:?}");
    assert_eq!((cues[1].start, cues[1].end), (at(10), at(12)));
    assert_eq!(cues[1].lines[0], "from a");
    assert_eq!(
        (cues[2].start, cues[2].lines[0].as_str()),
        (at(12), "from b")
    );
    // Not in this run / a slot beyond the table: refused, table unchanged.
    assert_eq!(
        adapter.try_take_subtitles(request("other", vec![(0, None)])),
        Err(SubtitleTakeError::NotInRun)
    );
    assert_eq!(
        adapter.try_take_subtitles(request("hls-1", vec![(0, None), (5, None)])),
        Err(SubtitleTakeError::NotInRun)
    );
    assert_eq!(
        adapter.subtitle_routes("hls-1"),
        Some(vec![Some("cam_b".to_owned()), None])
    );
}

/// A run handle for subtitle tests: one HLS output `hls-1` with a 2-slot
/// route table (`cam_a`, unpatched) and its tick cell.
fn subtitle_run_handle() -> (
    OutputRoutingHandle,
    crate::subtitle_slots::SubtitleRoutes,
    Arc<AtomicU64>,
) {
    let (_r, h, _aux) = router(
        1,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let routes = crate::subtitle_slots::subtitle_routes(vec![Some("cam_a".to_owned()), None]);
    let tick = Arc::new(AtomicU64::new(0));
    let h = h.with_subtitles(
        vec![("hls-1".to_owned(), Arc::clone(&routes))],
        Arc::clone(&tick),
    );
    (h, routes, tick)
}

fn subtitle_request(
    output: &str,
    slots: Vec<(usize, Option<String>)>,
) -> multiview_control::output_routing::SubtitleTakeRequest {
    multiview_control::output_routing::SubtitleTakeRequest {
        operation_id: "op".to_owned(),
        output: output.to_owned(),
        slots,
        principal: "p".to_owned(),
    }
}

/// Review INV-1: a take that loaded the run's handle and was paused across
/// the run's END must not mutate the ended run's table nor report applied;
/// after the stop the adapter answers `Busy` and has no live readback.
#[test]
fn a_subtitle_take_paused_across_the_run_end_never_mutates_the_ended_run() {
    use multiview_control::output_routing::{OutputRouting, SubtitleTakeError};
    let (h, routes, _tick) = subtitle_run_handle();
    let h = Arc::new(h);
    let slot = output_routing_slot();
    slot.store(Some(Arc::clone(&h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    // The take "loaded" the handle (it holds `paused`) and is descheduled.
    let paused = slot.load().unwrap();
    // The run ends (its teardown drops the guard).
    drop(SubtitleRunEnd(Arc::clone(&h)));
    // The take resumes on the handle it loaded: refused, nothing stored.
    assert_eq!(
        paused.repoint_subtitles("hls-1", &[(0, Some("cam_b".to_owned()))]),
        Err(SubtitleRepoint::Ended)
    );
    assert_eq!(routes.load().to_vec(), vec![Some("cam_a".to_owned()), None]);
    // Through the adapter: Busy, and the live readback is gone.
    assert_eq!(
        adapter.try_take_subtitles(subtitle_request("hls-1", vec![(0, None)])),
        Err(SubtitleTakeError::Busy)
    );
    assert_eq!(adapter.subtitle_routes("hls-1"), None);
    assert!(!h.subtitles_live());
}

/// Review INV-1: a take paused across a run REPLACEMENT (run 1 ends, run 2
/// publishes its handle) never touches either table through the obsolete
/// handle; a new take re-points run 2 only.
#[test]
fn a_subtitle_take_paused_across_a_run_replacement_never_mutates_either_run() {
    use multiview_control::output_routing::OutputRouting;
    let (h1, routes1, _t1) = subtitle_run_handle();
    let (h2, routes2, _t2) = subtitle_run_handle();
    let (h1, h2) = (Arc::new(h1), Arc::new(h2));
    let slot = output_routing_slot();
    slot.store(Some(Arc::clone(&h1)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let paused = slot.load().unwrap();
    // Replacement: run 1 ends, run 2 publishes.
    drop(SubtitleRunEnd(Arc::clone(&h1)));
    slot.store(Some(Arc::clone(&h2)));
    assert_eq!(
        paused.repoint_subtitles("hls-1", &[(0, Some("cam_b".to_owned()))]),
        Err(SubtitleRepoint::Ended)
    );
    assert_eq!(routes1.load()[0].as_deref(), Some("cam_a"));
    assert_eq!(routes2.load()[0].as_deref(), Some("cam_a"));
    // A fresh take reaches run 2.
    assert!(adapter
        .try_take_subtitles(subtitle_request(
            "hls-1",
            vec![(0, Some("cam_b".to_owned()))]
        ))
        .is_ok());
    assert_eq!(routes2.load()[0].as_deref(), Some("cam_b"));
    assert_eq!(routes1.load()[0].as_deref(), Some("cam_a"));
}

/// Review INV-2: the bake consumer can shed ticks, so the answered tick is
/// the last tick the sampler FINISHED before the swap (never a promised
/// landing tick), and the re-patch lands on the first sampled tick after it,
/// whatever its index.
#[test]
fn a_subtitle_take_reports_the_last_finished_tick_and_lands_on_the_next_sampled_one() {
    use crate::subtitle_slots::{CueResolver, SubtitleOutputSampler, SubtitleRun};
    use multiview_control::output_routing::OutputRouting;
    use multiview_output::hls::subtitle::subtitle_feed_with_capacity;
    let (h, routes, tick) = subtitle_run_handle();
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let (feed, rx) = subtitle_feed_with_capacity(64);
    let resolve: CueResolver = Box::new(|id, _| match id {
        "cam_a" => Some(multiview_output::hls::bound_cue_lines(&["from a"])),
        "cam_b" => Some(multiview_output::hls::bound_cue_lines(&["from b"])),
        _ => None,
    });
    let mut run = SubtitleRun::new(
        vec![SubtitleOutputSampler::new(Arc::clone(&routes), feed, 2)],
        resolve,
        CADENCE,
    )
    .with_tick_cell(Arc::clone(&tick));
    run.tick(10);
    // The take: tick 10 used the old table; nothing promises 11.
    assert_eq!(
        adapter.try_take_subtitles(subtitle_request(
            "hls-1",
            vec![(0, Some("cam_b".to_owned()))]
        )),
        Ok(10)
    );
    // Ticks 11..19 are shed; the next sampled tick (20) applies it.
    run.tick(20);
    let at = |t: i64| MediaTime::from_tick(t, CADENCE);
    let cues = rx.drain();
    assert_eq!(cues.len(), 3, "{cues:?}");
    assert_eq!((cues[1].start, cues[1].end), (at(10), at(20)));
    assert_eq!(
        (cues[2].start, cues[2].lines[0].as_str()),
        (at(20), "from b")
    );
}

/// Review INV-2, concurrent: the sampler runs on its own thread sampling
/// every 7th tick while a re-point lands; the answered tick is one the old
/// route was sampled on, the new source first appears on a sampled tick
/// strictly after it, and no old-source cue opens after that.
#[test]
fn a_concurrent_subtitle_repoint_lands_after_the_answered_tick() {
    use crate::subtitle_slots::{CueResolver, SubtitleOutputSampler, SubtitleRun};
    use multiview_control::output_routing::OutputRouting;
    use multiview_output::hls::subtitle::subtitle_feed_with_capacity;
    use std::sync::atomic::AtomicBool;
    let (h, routes, tick) = subtitle_run_handle();
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let (feed, rx) = subtitle_feed_with_capacity(4096);
    let resolve: CueResolver = Box::new(|id, _| match id {
        "cam_a" => Some(multiview_output::hls::bound_cue_lines(&["from a"])),
        "cam_b" => Some(multiview_output::hls::bound_cue_lines(&["from b"])),
        _ => None,
    });
    let mut run = SubtitleRun::new(
        vec![SubtitleOutputSampler::new(Arc::clone(&routes), feed, 2)],
        resolve,
        CADENCE,
    )
    .with_tick_cell(Arc::clone(&tick));
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&done);
    let sampler = std::thread::spawn(move || {
        let mut t = 7_u64;
        let mut after = 0;
        while after < 20 {
            run.tick(t);
            t += 7;
            if stop.load(Ordering::Acquire) {
                after += 1;
            }
        }
    });
    while tick.load(Ordering::Acquire) < 700 {
        std::thread::yield_now();
    }
    let answered = adapter
        .try_take_subtitles(subtitle_request(
            "hls-1",
            vec![(0, Some("cam_b".to_owned()))],
        ))
        .unwrap();
    done.store(true, Ordering::Release);
    sampler.join().unwrap();
    let cues = rx.drain();
    let landed = cues
        .iter()
        .find(|cue| cue.lines[0] == "from b")
        .expect("the new source was sampled")
        .start;
    let answered_at = MediaTime::from_tick(i64::try_from(answered).unwrap(), CADENCE);
    assert!(
        answered >= 700 && answered % 7 == 0,
        "a sampled tick: {answered}"
    );
    assert!(landed > answered_at, "{landed:?} after {answered_at:?}");
    // The old cue closes exactly where the new one opens (one tick).
    let closed = cues
        .iter()
        .find(|cue| cue.lines[0] == "from a" && !cue.is_open())
        .expect("the old cue closed");
    assert_eq!(closed.end, landed);
}

/// Review INV2-1: the bake consumer's exit (its guard dropped, for any
/// reason) ends subtitle admission wait-free: a later take is `Busy`, the
/// table is unchanged and there is no live readback.
#[test]
fn the_consumer_exit_ends_subtitle_admission() {
    use multiview_control::output_routing::{OutputRouting, SubtitleTakeError};
    let (h, routes, _tick) = subtitle_run_handle();
    let h = Arc::new(h);
    let exit = h.subtitle_consumer_exit();
    let slot = output_routing_slot();
    slot.store(Some(Arc::clone(&h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    assert!(adapter.subtitle_routes("hls-1").is_some());
    drop(exit);
    assert_eq!(
        adapter.try_take_subtitles(subtitle_request(
            "hls-1",
            vec![(0, Some("cam_b".to_owned()))]
        )),
        Err(SubtitleTakeError::Busy)
    );
    assert_eq!(routes.load().to_vec(), vec![Some("cam_a".to_owned()), None]);
    assert_eq!(adapter.subtitle_routes("hls-1"), None);
    assert!(!h.subtitles_live());
}

/// Review COR2-1 / INV2-2, deterministic: a sample of tick 11 loads the OLD
/// table and is paused in its resolver; a take swaps (answering the
/// completed lower bound 10); tick 11 completes with the old source; the
/// first table read that starts after the swap (tick 12) uses the new one.
/// Before any sample the answered bound is 0.
#[test]
fn an_in_flight_sample_finishes_on_the_old_table_and_the_next_read_sees_the_take() {
    use crate::subtitle_slots::{CueResolver, SubtitleOutputSampler, SubtitleRun};
    use multiview_control::output_routing::OutputRouting;
    use multiview_output::hls::subtitle::subtitle_feed_with_capacity;
    use std::sync::Barrier;
    let (h, routes, tick) = subtitle_run_handle();
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = Arc::new(crate::output_routing_control::OutputRoutingAdapter::new(
        Arc::clone(&slot),
    ));
    let (feed, rx) = subtitle_feed_with_capacity(64);
    // The resolver parks tick 11 (after its table load) on two barriers.
    let paused = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let (p, r) = (Arc::clone(&paused), Arc::clone(&resume));
    let at = |t: i64| MediaTime::from_tick(t, CADENCE);
    let tick11 = at(11);
    let resolve: CueResolver = Box::new(move |id, now| {
        if now == tick11 && id == "cam_a" {
            p.wait();
            r.wait();
        }
        match id {
            "cam_a" => Some(multiview_output::hls::bound_cue_lines(&["from a"])),
            "cam_b" => Some(multiview_output::hls::bound_cue_lines(&["from b"])),
            _ => None,
        }
    });
    let mut run = SubtitleRun::new(
        vec![SubtitleOutputSampler::new(Arc::clone(&routes), feed, 2)],
        resolve,
        CADENCE,
    )
    .with_tick_cell(Arc::clone(&tick));
    run.tick(10);
    let sampler = std::thread::spawn(move || {
        run.tick(11);
        run
    });
    paused.wait();
    // Tick 11 is in flight on the old table: the take swaps now.
    assert_eq!(
        adapter.try_take_subtitles(subtitle_request(
            "hls-1",
            vec![(0, Some("cam_b".to_owned()))]
        )),
        Ok(10),
        "a completed-tick lower bound observed before the swap"
    );
    resume.wait();
    let mut run = sampler.join().unwrap();
    assert_eq!(tick.load(Ordering::Acquire), 11);
    // Tick 11 finished on the old source: no change, no cue.
    let cues = rx.drain();
    assert_eq!(cues.len(), 1, "only tick 10's open cue: {cues:?}");
    assert_eq!(cues[0].lines[0], "from a");
    run.tick(12);
    let cues = rx.drain();
    assert_eq!(cues.len(), 2, "{cues:?}");
    assert_eq!((cues[0].start, cues[0].end), (at(10), at(12)));
    assert_eq!(
        (cues[1].start, cues[1].lines[0].as_str()),
        (at(12), "from b")
    );

    // Pre-first-sample: the bound is 0 (no tick need have completed).
    let (h2, _routes2, _tick2) = subtitle_run_handle();
    assert_eq!(
        h2.repoint_subtitles("hls-1", &[(0, None)]),
        Ok(0),
        "0 before any completed sample"
    );
}

/// Review COR2-1 / INV2-2: two takes before the next table read — both
/// answer `applied` (each swapped the table), but the superseded one is
/// never sampled: the next read sees only the last.
#[test]
fn a_take_superseded_before_the_next_read_is_never_sampled() {
    use crate::subtitle_slots::{CueResolver, SubtitleOutputSampler, SubtitleRun};
    use multiview_control::output_routing::OutputRouting;
    use multiview_output::hls::subtitle::subtitle_feed_with_capacity;
    let (h, routes, tick) = subtitle_run_handle();
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let (feed, rx) = subtitle_feed_with_capacity(64);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    let resolve: CueResolver = Box::new(move |id, _| {
        log.lock().unwrap().push(id.to_owned());
        Some(multiview_output::hls::bound_cue_lines(&[format!(
            "from {id}"
        )
        .as_str()]))
    });
    let mut run = SubtitleRun::new(
        vec![SubtitleOutputSampler::new(Arc::clone(&routes), feed, 2)],
        resolve,
        CADENCE,
    )
    .with_tick_cell(Arc::clone(&tick));
    run.tick(10);
    for source in ["cam_b", "cam_c"] {
        assert_eq!(
            adapter.try_take_subtitles(subtitle_request(
                "hls-1",
                vec![(0, Some(source.to_owned()))]
            )),
            Ok(10)
        );
    }
    run.tick(11);
    assert_eq!(
        *asked.lock().unwrap(),
        vec!["cam_a", "cam_c"],
        "cam_b never read"
    );
    let cues = rx.drain();
    assert!(
        cues.iter().all(|cue| cue.lines[0] != "from cam_b"),
        "{cues:?}"
    );
    assert_eq!(cues.last().unwrap().lines[0], "from cam_c");
}

/// Review COR3-1: after the consumer exited (the tables are still held
/// until teardown clears them), a take for an output absent from the run is
/// `Busy`, not `NotInRun`: the ended check precedes the output lookup. In a
/// live run the same take is `NotInRun`, and the state is not left stuck.
#[test]
fn after_consumer_exit_an_absent_output_is_busy_not_not_in_run() {
    use multiview_control::output_routing::{OutputRouting, SubtitleTakeError};
    let (h, _routes, _tick) = subtitle_run_handle();
    let h = Arc::new(h);
    let exit = h.subtitle_consumer_exit();
    let slot = output_routing_slot();
    slot.store(Some(Arc::clone(&h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    // Live: absent output is NotInRun, twice (the lookup failure does not
    // leave admission stuck), and a present one still applies.
    for _ in 0..2 {
        assert_eq!(
            adapter.try_take_subtitles(subtitle_request("absent", vec![(0, None)])),
            Err(SubtitleTakeError::NotInRun)
        );
    }
    assert!(adapter
        .try_take_subtitles(subtitle_request("hls-1", vec![(1, None)]))
        .is_ok());
    drop(exit);
    assert!(
        h.subtitle_routes_for_test("hls-1").is_some(),
        "tables still held"
    );
    assert_eq!(
        adapter.try_take_subtitles(subtitle_request("absent", vec![(0, None)])),
        Err(SubtitleTakeError::Busy)
    );
}

/// Review INV3-1, exit BEFORE publication: the consumer exits while a take
/// is about to be admitted; the take finds the run ended at its one
/// admission point, publishes nothing, and is `Busy`.
#[test]
fn a_consumer_exit_before_admission_publishes_nothing() {
    use multiview_control::output_routing::{OutputRouting, SubtitleTakeError};
    let (h, routes, _tick) = subtitle_run_handle();
    let h = Arc::new(h);
    let exit = Mutex::new(Some(h.subtitle_consumer_exit()));
    let slot = output_routing_slot();
    slot.store(Some(Arc::clone(&h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let stages = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&stages);
    h.set_repoint_hook(Box::new(move |stage| log.lock().unwrap().push(stage)));
    // The exit lands first (the take has loaded the handle, not admitted).
    drop(exit.lock().unwrap().take());
    assert_eq!(
        adapter.try_take_subtitles(subtitle_request(
            "hls-1",
            vec![(0, Some("cam_b".to_owned()))]
        )),
        Err(SubtitleTakeError::Busy)
    );
    assert!(stages.lock().unwrap().is_empty(), "never admitted");
    assert_eq!(routes.load().to_vec(), vec![Some("cam_a".to_owned()), None]);
}

/// Review INV3-1, exit AFTER publication: a take is admitted and publishes;
/// the consumer samples the new route and exits (its guard ends admission)
/// while the take is still between publication and return. The take stays
/// applied: the table is NOT rolled back (what the consumer sampled is what
/// is applied and then persisted), and later takes are `Busy`.
#[test]
fn a_consumer_exit_after_publication_keeps_the_take_applied() {
    use crate::subtitle_slots::{CueResolver, SubtitleOutputSampler, SubtitleRun};
    use multiview_control::output_routing::{OutputRouting, SubtitleTakeError};
    use multiview_output::hls::subtitle::subtitle_feed_with_capacity;
    let (h, routes, tick) = subtitle_run_handle();
    let h = Arc::new(h);
    let slot = output_routing_slot();
    slot.store(Some(Arc::clone(&h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let (feed, rx) = subtitle_feed_with_capacity(64);
    let resolve: CueResolver = Box::new(|id, _| {
        Some(multiview_output::hls::bound_cue_lines(&[format!(
            "from {id}"
        )
        .as_str()]))
    });
    let run = SubtitleRun::new(
        vec![SubtitleOutputSampler::new(Arc::clone(&routes), feed, 2)],
        resolve,
        CADENCE,
    )
    .with_tick_cell(Arc::clone(&tick));
    // The consumer: its run and its exit guard.
    let consumer = Mutex::new(Some((run, h.subtitle_consumer_exit())));
    consumer.lock().unwrap().as_mut().unwrap().0.tick(10);
    let consumer = Arc::new(consumer);
    let on_publish = Arc::clone(&consumer);
    h.set_repoint_hook(Box::new(move |stage| {
        if stage == RepointStage::Published {
            // Paused after publication: the consumer samples the new route,
            // then exits (dropping its guard).
            let (mut run, exit) = on_publish.lock().unwrap().take().unwrap();
            run.tick(11);
            drop(exit);
            drop(run);
        }
    }));
    assert_eq!(
        adapter.try_take_subtitles(subtitle_request(
            "hls-1",
            vec![(0, Some("cam_b".to_owned()))]
        )),
        Ok(10),
        "applied: it was published (and sampled)"
    );
    let cues = rx.drain();
    assert_eq!(cues.last().unwrap().lines[0], "from cam_b", "{cues:?}");
    assert_eq!(
        routes.load().to_vec(),
        vec![Some("cam_b".to_owned()), None],
        "never rolled back"
    );
    assert!(!h.subtitles_live());
    assert_eq!(
        adapter.try_take_subtitles(subtitle_request("hls-1", vec![(0, None)])),
        Err(SubtitleTakeError::Busy)
    );
}

// ---- Atomic multi-crosspoint sets (ADR-0110 §12.8, #308) ----

use multiview_engine::patch_set::{ArmState, SetArm, SetRefusal, SET_ADOPT_DEADLINE_TICKS};

fn take_set(
    op: &str,
    principal: &str,
    members: &[(usize, PictureBus)],
    arm: Option<&Arc<SetArm>>,
) -> TakeSet {
    TakeSet {
        operation_id: op.to_owned(),
        principal: principal.to_owned(),
        members: members
            .iter()
            .map(|(o, bus)| take("ignored", *o, bus.clone()))
            .collect(),
        arm: arm.map(Arc::clone),
    }
}

fn cam2() -> PictureBus {
    PictureBus::Source("cam2".to_owned())
}

/// Stand-in for the switcher on the output clock: compose the armed patch
/// at its proposed tick once the clock reaches it.
fn clock_composes(arm: &SetArm, t: u64) -> bool {
    arm.state() == ArmState::Proposed
        && arm.tick() <= t
        && arm.begin_apply(arm.tick())
        && arm.commit(arm.tick())
}

fn program_is_contiguous(x: &Harness, last: u64) {
    let o0: Vec<i64> = x
        .windows_of(0)
        .iter()
        .filter_map(|w| w.first().map(|p| p.0))
        .collect();
    assert_eq!(
        o0.len(),
        usize::try_from(last).unwrap(),
        "one window per tick"
    );
    assert!(
        o0.windows(2).all(|w| w[1] == w[0] + 1),
        "Program PTS step constant: {o0:?}"
    );
}

#[test]
fn a_set_lands_every_member_and_the_mixer_half_at_one_tick() {
    let mut x = harness(4, 6, None);
    for t in 0..3 {
        x.tick(t);
    }
    // Output 2 starts on `cam` (a single take).
    x.h.try_take(take("pre", 2, src())).unwrap();
    let mut t = 3;
    while x.d.binding_video_key(2) == Some(0) && t < 60 {
        x.tick(t);
        t += 1;
    }
    let _ = x.results();
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready(), "the mixer half validated and primed");
    // Program→cam, cam→cam2, and Program→Program (already there).
    x.h.try_take_set(take_set(
        "salvo",
        "p",
        &[(1, src()), (2, cam2()), (3, PictureBus::Program)],
        Some(&arm),
    ))
    .unwrap();
    let mut outcomes = Vec::new();
    let end = t + 120;
    while t < end && outcomes.len() < 3 {
        x.tick(t);
        clock_composes(&arm, t);
        outcomes.extend(x.outcomes.try_iter().filter(|o| o.operation_id == "salvo"));
        t += 1;
    }
    assert_eq!(arm.state(), ArmState::Committed);
    let at = arm.tick();
    let got: Vec<(usize, u64, TakeResult)> = outcomes
        .iter()
        .map(|o| (o.output_index, o.tick, o.outcome))
        .collect();
    assert_eq!(got.len(), 3, "{got:?}");
    for o in [1, 2, 3] {
        assert!(
            got.contains(&(o, at, TakeResult::Applied)),
            "output {o} applied at T={at}: {got:?}"
        );
    }
    // Every moved output's first window on its new feed starts at T, on a
    // self-contained RAP.
    for o in [1, 2] {
        let w = x
            .windows_of(o)
            .into_iter()
            .find(|w| w.first().is_some_and(|p| p.0 == i64::try_from(at).unwrap()))
            .unwrap();
        assert!(w[0].1, "output {o}: the window at T opens on a RAP");
        let ptss: Vec<i64> = x
            .windows_of(o)
            .iter()
            .filter_map(|w| w.first().map(|p| p.0))
            .collect();
        assert!(ptss.windows(2).all(|w| w[1] == w[0] + 1), "{ptss:?}");
    }
    assert_ne!(x.d.binding_video_key(1), Some(0));
    assert_ne!(x.d.binding_video_key(2), x.d.binding_video_key(1));
    assert_eq!(x.d.binding_video_key(3), Some(0));
    assert_eq!(x.d.move_groups(), 0, "the group was released");
    for _ in 0..2 {
        x.tick(t);
        t += 1;
    }
    program_is_contiguous(&x, t - 1);
    assert_eq!(x.h.snapshot().sets_pending, 0);
    assert_eq!(x.h.snapshot().set_partial, 0);
}

#[test]
fn a_member_never_fresh_refuses_the_whole_set_and_releases_everything() {
    let mut x = harness(3, 6, None);
    x.tick(0);
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready());
    x.h.try_take_set(take_set(
        "salvo",
        "p",
        &[(1, src()), (2, PictureBus::Source("ghost".to_owned()))],
        Some(&arm),
    ))
    .unwrap();
    let mut got = Vec::new();
    let mut t = 1;
    while t <= 1 + SET_ADOPT_DEADLINE_TICKS {
        x.tick(t);
        clock_composes(&arm, t);
        got.extend(
            x.outcomes
                .try_iter()
                .map(|o| (o.output_index, o.tick, o.outcome)),
        );
        t += 1;
    }
    // Freshness is bounded at TAKE_PRIME_DEADLINE_TICKS (§12.8 "Bounds"),
    // well inside the 150-tick adoption deadline.
    let at = 1 + TAKE_PRIME_DEADLINE_TICKS;
    let refused = TakeResult::Refused(RefuseReason::FeedNotFresh);
    assert_eq!(got, vec![(1, at, refused), (2, at, refused)]);
    assert_eq!(
        arm.reason(),
        Some(SetRefusal::FeedNotFresh),
        "mixer unchanged"
    );
    assert_eq!(x.d.binding_video_key(1), Some(0));
    assert_eq!(x.d.binding_video_key(2), Some(0));
    assert_eq!(x.h.snapshot().sets_pending, 0);
    for _ in 0..=LINGER_TICKS {
        x.tick(t);
        t += 1;
    }
    let snap = x.h.snapshot();
    assert_eq!(
        (snap.dynamic_encoders_live, snap.opens_in_flight),
        (0, 0),
        "reservations released"
    );
    program_is_contiguous(&x, t - 1);
}

#[test]
fn a_failed_member_open_refuses_the_whole_set_and_nothing_moves() {
    let calls = Arc::new(AtomicUsize::new(0));
    let encoded = Arc::new(AtomicUsize::new(0));
    let (c, e) = (Arc::clone(&calls), Arc::clone(&encoded));
    let open: OpenFn = Box::new(move |_| {
        if c.fetch_add(1, Ordering::Relaxed) == 1 {
            return Err(OpenError::Failed("device lost".to_owned()));
        }
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&e),
        });
        Ok(enc)
    });
    let mut x = harness(3, 6, Some(open));
    x.tick(0);
    x.h.try_take_set(take_set("salvo", "p", &[(1, src()), (2, cam2())], None))
        .unwrap();
    let mut got = Vec::new();
    for t in 1..60 {
        x.tick(t);
        got.extend(x.outcomes.try_iter().map(|o| (o.output_index, o.outcome)));
    }
    let refused = TakeResult::Refused(RefuseReason::EncoderNotReady);
    assert_eq!(got, vec![(1, refused), (2, refused)], "one refusal each");
    assert_eq!(x.d.binding_video_key(1), Some(0));
    assert_eq!(x.d.binding_video_key(2), Some(0));
    program_is_contiguous(&x, 59);
}

#[test]
fn a_set_over_the_principal_cap_is_refused_at_drain_and_never_starves_another() {
    let mut x = harness(5, 6, None);
    x.tick(0);
    // `p` holds one encoder. A caller count is not a cap (ADR-0122);
    // the open queue is what refuses the set below.
    x.h.try_take(take("held", 1, src())).unwrap();
    let mut t = 1;
    while x.d.binding_video_key(1) == Some(0) && t < 60 {
        x.tick(t);
        t += 1;
    }
    let _ = x.results();
    // The open queue is full before the set is admitted, so the whole
    // set is refused at that tick and nothing is reserved.
    x.r.fill_open_queue_for_test();
    x.h.try_take_set(take_set(
        "salvo",
        "p",
        &[(2, cam2()), (3, PictureBus::Source("ghost".to_owned()))],
        None,
    ))
    .unwrap();
    x.tick(t);
    let got: Vec<(usize, u64, TakeResult)> = x
        .outcomes
        .try_iter()
        .map(|o| (o.output_index, o.tick, o.outcome))
        .collect();
    let refused = TakeResult::Refused(RefuseReason::Capacity);
    assert_eq!(got, vec![(2, t, refused), (3, t, refused)]);
    assert_eq!(
        x.h.snapshot().opens_in_flight,
        OPEN_QUEUE,
        "the fillers hold the queue and the set reserved nothing"
    );
    // The fillers leave, so another principal's single take is admitted.
    // A caller count is not what let it through.
    x.r.drain_open_queue_for_test();
    let mut other = take("other", 4, cam2());
    other.principal = "q".to_owned();
    x.h.try_take(other).unwrap();
    let mut applied = false;
    for u in t + 1..t + 60 {
        x.tick(u);
        applied |= x
            .outcomes
            .try_iter()
            .any(|o| o.operation_id == "other" && o.outcome == TakeResult::Applied);
    }
    assert!(applied, "q's take was never starved");
    assert_eq!(x.d.binding_video_key(1), Some(1), "p's session unchanged");
    assert_eq!(x.h.snapshot().dynamic_encoders_live, 2);
    assert_eq!(
        x.d.binding_video_key(2),
        Some(0),
        "the refused set never moved"
    );
}

#[test]
fn a_single_take_on_a_member_output_supersedes_the_whole_set() {
    let mut x = harness(3, 6, None);
    x.tick(0);
    let arm = Arc::new(SetArm::new());
    x.h.try_take_set(take_set(
        "salvo",
        "p",
        &[(1, src()), (2, cam2())],
        Some(&arm),
    ))
    .unwrap();
    x.tick(1);
    x.tick(2);
    x.h.try_take(take("single", 2, PictureBus::Program))
        .unwrap();
    x.tick(3);
    let got: Vec<(String, usize, TakeResult)> = x
        .outcomes
        .try_iter()
        .map(|o| (o.operation_id, o.output_index, o.outcome))
        .collect();
    assert!(
        got.contains(&("salvo".into(), 1, TakeResult::Superseded)),
        "{got:?}"
    );
    assert!(
        got.contains(&("salvo".into(), 2, TakeResult::Superseded)),
        "{got:?}"
    );
    assert!(
        got.contains(&("single".into(), 2, TakeResult::Applied)),
        "{got:?}"
    );
    assert_eq!(arm.reason(), Some(SetRefusal::Superseded));
    for t in 4..100 {
        x.tick(t);
    }
    assert!(
        x.results().is_empty(),
        "no late outcome of the superseded set"
    );
    assert_eq!(x.d.binding_video_key(1), Some(0));
    assert_eq!(x.d.binding_video_key(2), Some(0));
}

#[test]
fn an_encoder_dying_after_the_mixer_commit_is_a_counted_partial_fault() {
    let mut x = harness(3, 6, None);
    x.tick(0);
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready());
    x.h.try_take_set(take_set(
        "salvo",
        "p",
        &[(1, src()), (2, cam2())],
        Some(&arm),
    ))
    .unwrap();
    let mut t = 1;
    while arm.state() != ArmState::Proposed && t < 100 {
        x.tick(t);
        t += 1;
    }
    // The clock composes the mixer half at T …
    assert!(arm.begin_apply(arm.tick()) && arm.commit(arm.tick()));
    // … and output 1's encoder dies before window T is decided.
    let key =
        x.r.dynamic_keys()
            .into_iter()
            .find(|k| k.0 == src())
            .unwrap()
            .3;
    x.r.close(key, &mut x.d);
    let mut got = Vec::new();
    for u in t..t + 20 {
        x.tick(u);
        got.extend(x.outcomes.try_iter().map(|o| (o.output_index, o.outcome)));
    }
    let refused = TakeResult::Refused(RefuseReason::EncoderNotReady);
    assert_eq!(got, vec![(1, refused), (2, refused)]);
    assert_eq!(x.h.snapshot().set_partial, 1);
    assert_eq!(x.d.binding_video_key(2), Some(0), "no output moved");
    assert_eq!(arm.state(), ArmState::Committed);
}

#[test]
fn a_wedged_member_open_never_delays_program_and_refuses_the_set() {
    let (_hold, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let open: OpenFn = Box::new(move |_| {
        let _ = wait.lock().unwrap().recv();
        Err(OpenError::Failed("unreachable".to_owned()))
    });
    let mut x = harness(3, 6, Some(open));
    x.tick(0);
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready());
    x.h.try_take_set(take_set(
        "salvo",
        "p",
        &[(1, src()), (2, PictureBus::Program)],
        Some(&arm),
    ))
    .unwrap();
    for t in 1..=OPEN_DEADLINE_TICKS + 5 {
        x.tick(t);
        assert_eq!(x.windows_of(0).len(), usize::try_from(t).unwrap());
        assert_eq!(x.windows_of(2).len(), usize::try_from(t).unwrap());
    }
    let refused = TakeResult::Refused(RefuseReason::EncoderNotReady);
    assert_eq!(x.results(), vec![refused, refused]);
    assert_eq!(arm.reason(), Some(SetRefusal::EncoderNotReady));
    assert_eq!(x.h.snapshot().opens_in_flight, 0);
}

/// R3 chaos: a salvo flood against the bounded mailbox. Most submissions
/// are refused busy, the router's per-tick work stays bounded, Program is
/// contiguous throughout and nothing grows beyond its cap.
#[test]
fn a_salvo_flood_is_bounded_and_never_disturbs_program() {
    const OUTPUTS: usize = 6;
    const MAX: usize = 4;
    let mut x = harness(OUTPUTS, MAX, None);
    x.tick(0);
    let buses = [src(), cam2(), PictureBus::Program];
    let (mut accepted, mut busy, mut settled) = (0_usize, 0_usize, 0_usize);
    let mut arms = Vec::new();
    let mut t = 1;
    for i in 0..2_000_usize {
        let a = 1 + i % (OUTPUTS - 1);
        let b = 1 + (i + 2) % (OUTPUTS - 1);
        let arm = (i % 3 == 0).then(|| {
            let arm = Arc::new(SetArm::new());
            assert!(arm.switcher_ready());
            arm
        });
        let set = take_set(
            &format!("s{i}"),
            if i % 2 == 0 { "p" } else { "q" },
            &[(a, buses[i % 3].clone()), (b, buses[(i + 1) % 3].clone())],
            arm.as_ref(),
        );
        match x.h.try_take_set(set) {
            Ok(()) => {
                accepted += 1;
                arms.extend(arm);
            }
            Err(TakeBusy) => busy += 1,
        }
        // 100 submissions per tick: the 64-slot mailbox refuses the rest.
        if i % 100 == 99 {
            x.tick(t);
            for arm in &arms {
                clock_composes(arm, t);
            }
            settled += x.outcomes.try_iter().count();
            let snap = x.h.snapshot();
            assert!(snap.dynamic_encoders_live + snap.opens_in_flight <= MAX);
            assert!(snap.sets_pending < OUTPUTS, "at most one set per output");
            assert!(x.d.move_groups() < OUTPUTS);
            t += 1;
        }
    }
    assert_eq!(accepted + busy, 2_000);
    assert!(busy > 0, "the bounded mailbox refused part of the flood");
    assert!(accepted >= TAKE_MAILBOX);
    // Let every in-flight set settle (bounded by the adoption deadline).
    for _ in 0..SET_ADOPT_DEADLINE_TICKS + 40 {
        x.tick(t);
        for arm in &arms {
            clock_composes(arm, t);
        }
        settled += x.outcomes.try_iter().count();
        t += 1;
    }
    assert_eq!(x.h.snapshot().sets_pending, 0, "every set settled");
    assert_eq!(x.d.move_groups(), 0);
    assert!(settled > 0);
    assert!(
        arms.iter().all(|a| a.state().is_terminal()),
        "no arm left open"
    );
    assert!(
        x.max_router < std::time::Duration::from_millis(200),
        "router work per tick stays within one 5 fps period: {:?}",
        x.max_router
    );
    program_is_contiguous(&x, t - 1);
}

#[test]
fn the_control_adapter_maps_a_set_onto_its_members_and_refuses_it_whole() {
    use multiview_control::output_routing::{
        OutputRouting, OutputTakeRequest, OutputTakeSet, RoutedFeed, TakeSubmitError,
    };
    let (mut r, h, _aux) = router(
        3,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let run_output = |id: &str, routable: bool| RunOutput {
        id: Some(id.into()),
        codec_name: String::new(),
        settings: 0,
        feed_format: None,
        base_format: None,
        routable,
        program_audio: false,
        audio_capability: multiview_config::OutputAudioCapability::new(
            multiview_config::TrackDelivery::None,
            multiview_config::TrackCapacity::AtMost(0),
        ),
    };
    let h = h.with_outputs(vec![
        run_output("a", true),
        run_output("b", true),
        run_output("hw", false),
    ]);
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let outcomes = adapter.subscribe_outcomes().unwrap();
    let member = |output: &str, video: Option<RoutedFeed>| OutputTakeRequest {
        operation_id: "ignored".into(),
        output: output.into(),
        video,
        audio: None,
        layout: None,
        principal: "ignored".into(),
    };
    let set = |members| OutputTakeSet {
        operation_id: "salvo".into(),
        principal: "p".into(),
        members,
        arm: None,
    };
    // One unroutable member (a kind slice 1 cannot cut, an audio-only
    // member, an unknown output) refuses the set before anything is queued.
    for bad in [
        member("hw", Some(RoutedFeed::Program)),
        member("b", None),
        member("nope", Some(RoutedFeed::Program)),
    ] {
        assert_eq!(
            adapter.try_take_set(set(vec![member("a", Some(RoutedFeed::Program)), bad])),
            Err(TakeSubmitError::Unroutable)
        );
    }
    adapter
        .try_take_set(set(vec![
            member("a", Some(RoutedFeed::Program)),
            member("b", Some(RoutedFeed::Program)),
        ]))
        .unwrap();
    let mut d = dispatcher(3);
    for t in 0..4 {
        r.on_tick(t, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
            .unwrap();
    }
    let mut got = Vec::new();
    for _ in 0..200 {
        got.extend(
            outcomes
                .try_iter()
                .map(|o| (o.operation_id, o.output, o.outcome)),
        );
        if got.len() == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    got.sort();
    assert_eq!(
        got,
        vec![
            ("salvo".to_owned(), "a".to_owned(), "applied".to_owned()),
            ("salvo".to_owned(), "b".to_owned(), "applied".to_owned()),
        ],
        "one outcome per member, under the set's id"
    );
}

/// ADR-0113 / K2a: with a DSK defined, Clean carries the keyer's pixels, so
/// the control adapter refuses a Clean take `Unroutable` on both submit paths
/// — a single take and any member of a take set (the whole set, before
/// anything is queued) — even for a caller that skipped the plan gate.
#[test]
fn the_control_adapter_refuses_clean_with_a_dsk_on_single_takes_and_every_set_member() {
    use multiview_control::output_routing::{
        OutputRouting, OutputTakeRequest, OutputTakeSet, RoutedFeed, TakeSubmitError,
    };
    let run_output = |id: &str| RunOutput {
        id: Some(id.into()),
        codec_name: String::new(),
        settings: 0,
        feed_format: None,
        base_format: None,
        routable: true,
        program_audio: false,
        audio_capability: multiview_config::OutputAudioCapability::new(
            multiview_config::TrackDelivery::None,
            multiview_config::TrackCapacity::AtMost(0),
        ),
    };
    let member = |output: &str, video: RoutedFeed| OutputTakeRequest {
        operation_id: "ignored".into(),
        output: output.into(),
        video: Some(video),
        audio: None,
        layout: None,
        principal: "ignored".into(),
    };
    let set = |members| OutputTakeSet {
        operation_id: "salvo".into(),
        principal: "p".into(),
        members,
        arm: None,
    };
    let adapter_with = |dsk: bool| {
        let (r, h, aux) = router(
            3,
            6,
            Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
        );
        let h = h
            .with_outputs(vec![run_output("a"), run_output("b")])
            .with_dsk_defined(dsk);
        let slot = output_routing_slot();
        slot.store(Some(Arc::new(h)));
        let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
        (adapter, r, aux)
    };
    let (adapter, _r, _aux) = adapter_with(true);
    assert_eq!(
        adapter.try_take(member("a", RoutedFeed::Clean)),
        Err(TakeSubmitError::Unroutable),
        "a single Clean take with a DSK is unroutable"
    );
    for members in [
        vec![
            member("a", RoutedFeed::Program),
            member("b", RoutedFeed::Clean),
        ],
        vec![
            member("a", RoutedFeed::Clean),
            member("b", RoutedFeed::Program),
        ],
    ] {
        assert_eq!(
            adapter.try_take_set(set(members)),
            Err(TakeSubmitError::Unroutable),
            "a set with any Clean member is refused whole while a DSK is defined"
        );
    }
    // The same Clean member is admitted when no DSK is defined: the refusal
    // is the DSK rule, not a generic Clean refusal.
    let (adapter, _r, _aux) = adapter_with(false);
    assert_eq!(
        adapter.try_take_set(set(vec![
            member("a", RoutedFeed::Program),
            member("b", RoutedFeed::Clean),
        ])),
        Ok(())
    );
}

// ---- Review r1 regressions (#308) ----

/// Drive a two-member set with a mixer half until the router proposed `T`.
fn proposed_set(x: &mut Harness, arm: &Arc<SetArm>) -> u64 {
    assert!(arm.switcher_ready());
    x.h.try_take_set(take_set(
        "salvo",
        "p",
        &[(1, src()), (2, cam2())],
        Some(arm),
    ))
    .unwrap();
    let mut t = 1;
    while arm.state() != ArmState::Proposed && t < 100 {
        x.tick(t);
        t += 1;
    }
    assert_eq!(arm.state(), ArmState::Proposed);
    t
}

/// A-1: a single take superseding a member after the clock claimed (or
/// committed) `T` never splits the set: every output lands at `T` with
/// healthy encoders, no set-partial, and the later take applies afterwards.
fn a_supersede_racing_the_clock_never_splits_the_set(commit_first: bool) {
    let mut x = harness(3, 6, None);
    x.tick(0);
    let arm = Arc::new(SetArm::new());
    let mut t = proposed_set(&mut x, &arm);
    let at = arm.tick();
    assert!(arm.begin_apply(at), "the clock claims T");
    if commit_first {
        assert!(arm.commit(at));
    }
    // The later take arrives while the clock owns the set.
    x.h.try_take(take("later", 2, PictureBus::Program)).unwrap();
    x.tick(t);
    t += 1;
    if !commit_first {
        assert!(arm.commit(at), "the clock composed T");
    }
    let mut got = Vec::new();
    for u in t..t + 60 {
        x.tick(u);
        got.extend(
            x.outcomes
                .try_iter()
                .map(|o| (o.operation_id, o.output_index, o.tick, o.outcome)),
        );
    }
    for o in [1, 2] {
        assert!(
            got.contains(&("salvo".to_owned(), o, at, TakeResult::Applied)),
            "output {o} landed at T={at}: {got:?}"
        );
    }
    let later: Vec<_> = got.iter().filter(|g| g.0 == "later").collect();
    assert_eq!(later.len(), 1, "{got:?}");
    assert_eq!(later[0].3, TakeResult::Applied);
    assert!(later[0].2 >= at, "the later take applies after the set");
    assert!(
        !got.iter().any(|g| g.3 == TakeResult::Superseded),
        "{got:?}"
    );
    assert_eq!(x.h.snapshot().set_partial, 0, "never a split");
    assert_eq!(arm.state(), ArmState::Committed);
    assert_ne!(x.d.binding_video_key(1), Some(0), "output 1 moved at T");
    assert_eq!(
        x.d.binding_video_key(2),
        Some(0),
        "output 2 back on Program"
    );
    assert_eq!(x.r.sets.deferred.len(), 0);
}

#[test]
fn a_supersede_racing_begin_apply_never_splits_the_set() {
    a_supersede_racing_the_clock_never_splits_the_set(false);
}

#[test]
fn a_supersede_racing_commit_never_splits_the_set() {
    a_supersede_racing_the_clock_never_splits_the_set(true);
}

/// A-1: at most one deferred op per output, newest wins (the older one
/// reports Superseded), applied once the set resolved.
#[test]
fn deferred_takes_behind_an_owned_set_keep_only_the_newest() {
    let mut x = harness(3, 6, None);
    x.tick(0);
    let arm = Arc::new(SetArm::new());
    let mut t = proposed_set(&mut x, &arm);
    assert!(arm.begin_apply(arm.tick()));
    for op in ["d1", "d2", "d3"] {
        x.h.try_take(take(op, 2, PictureBus::Program)).unwrap();
    }
    x.tick(t);
    t += 1;
    assert_eq!(x.r.sets.deferred.len(), 1, "one deferred op per output");
    assert!(arm.commit(arm.tick()));
    let mut got = Vec::new();
    for u in t..t + 60 {
        x.tick(u);
        got.extend(x.outcomes.try_iter().map(|o| (o.operation_id, o.outcome)));
    }
    assert!(
        got.contains(&("d1".into(), TakeResult::Superseded)),
        "{got:?}"
    );
    assert!(
        got.contains(&("d2".into(), TakeResult::Superseded)),
        "{got:?}"
    );
    assert!(got.contains(&("d3".into(), TakeResult::Applied)), "{got:?}");
    assert_eq!(x.h.snapshot().set_partial, 0);
}

/// A live encoder whose RAPs carry a decoder configuration unlike the
/// output's (a different SPS/PPS).
struct OtherSetsEnc(FakeEnc);
impl VideoEncodeWorker for OtherSetsEnc {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        self.0.encode(item)
    }
    fn reorder_bound(&self) -> ReorderBound {
        ReorderBound::NoReorder
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        Ok(Vec::new())
    }
    fn force_keyframe(&mut self) {
        self.0.force_keyframe();
    }
}
impl LiveEncoder for OtherSetsEnc {
    fn start_at(&mut self, t0: u64) {
        self.0.start_at(t0);
    }
    fn time_base(&self) -> Rational {
        Rational::new(1, 5)
    }
    fn move_gate(&self) -> MoveGate {
        self.0.move_gate()
    }
    fn parameter_sets(&self) -> Option<ParameterSets> {
        Some(Box::new(|p: &EncodedPacket| {
            if p.is_keyframe() {
                multiview_ffmpeg::idr::RapParameterSets::Sets(vec![7, 7])
            } else {
                multiview_ffmpeg::idr::RapParameterSets::Absent
            }
        }))
    }
}

/// A-2: an out-of-band output whose destination carries another decoder
/// configuration refuses the whole set before `T` is proposed: every member
/// `FormatMismatch`, the arm refused (the mixer never commits), nothing moved.
#[test]
fn a_format_mismatch_is_found_before_the_set_is_proposed() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(OtherSetsEnc(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        }));
        Ok(enc)
    });
    let mut x = harness(3, 6, Some(open));
    // Output 2 carries its configuration out of band (fMP4, FLV, SDP); the
    // base key's RAPs carry sets [1].
    x.d = RenditionDispatcher::new(DispatchConfig {
        video_count: 1,
        audio_count: 0,
        video_time_base: vec![DtsTimeBase { num: 1, den: 5 }],
        audio_time_base: Vec::new(),
        bindings: (0..3)
            .map(|i| BindingConfig {
                output_index: i,
                video_key: Some(0),
                audio_tracks: Vec::new(),
                program_stage: 0,
                inband_parameter_changes_ok: i != 2,
                follows: None,
            })
            .collect(),
        first_tick: 0,
        cadence: CADENCE,
        video_move_gates: vec![Some(Box::new(|p: &EncodedPacket| p.is_keyframe()))],
    })
    .unwrap();
    x.d.set_parameter_sets(
        0,
        Box::new(|p: &EncodedPacket| {
            if p.is_keyframe() {
                multiview_ffmpeg::idr::RapParameterSets::Sets(vec![1])
            } else {
                multiview_ffmpeg::idr::RapParameterSets::Absent
            }
        }),
    )
    .unwrap();
    for t in 0..7 {
        x.tick(t);
    }
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready());
    x.h.try_take_set(take_set(
        "salvo",
        "p",
        &[(1, src()), (2, cam2())],
        Some(&arm),
    ))
    .unwrap();
    let mut got = Vec::new();
    let mut proposed = false;
    for t in 7..80 {
        x.tick(t);
        proposed |= matches!(arm.state(), ArmState::Proposed | ArmState::Applying);
        clock_composes(&arm, t);
        got.extend(x.outcomes.try_iter().map(|o| (o.output_index, o.outcome)));
    }
    let refused = TakeResult::Refused(RefuseReason::FormatMismatch);
    assert_eq!(got, vec![(1, refused), (2, refused)], "{got:?}");
    assert!(!proposed, "never proposed");
    assert_eq!(arm.reason(), Some(SetRefusal::FormatMismatch));
    assert_eq!(x.d.binding_video_key(1), Some(0));
    assert_eq!(x.d.binding_video_key(2), Some(0));
    assert_eq!(x.d.move_groups(), 0);
}

#[test]
fn atomic_audio_only_stays_on_current_picture_and_fades_at_commit() {
    let mut x = audio_harness(
        3,
        CADENCE,
        Box::new(|_| panic!("audio-only must not open a video encoder")),
    );
    let mut t = x.run(0, 4);
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready());
    let before = x.h.snapshot();
    let mut set = take_set("audio-only", "p", &[(1, src()), (2, src())], Some(&arm));
    for member in &mut set.members {
        member.bus = None;
        member.audio = Some(bars_src());
    }
    x.h.try_take_set(set).unwrap();
    let mut outcomes = Vec::new();
    for _ in 0..120 {
        x.tick(t);
        clock_composes(&arm, t);
        outcomes.extend(x.outcomes.try_iter());
        t += 1;
        if outcomes.len() >= 2 {
            break;
        }
    }
    assert_eq!(
        arm.state(),
        ArmState::Committed,
        "reason={:?}, outcomes={:?}",
        arm.reason(),
        outcomes
            .iter()
            .map(|o| (o.output_index, o.tick, o.outcome))
            .collect::<Vec<_>>()
    );
    assert_eq!(outcomes.len(), 2);
    for output in [1, 2] {
        assert!(outcomes.iter().any(|o| o.output_index == output
            && o.tick == arm.tick()
            && o.outcome == TakeResult::Applied
            && o.audio == Some(bars_src())));
        assert_eq!(x.d.binding_video_key(output), Some(0));
        let after = x.h.snapshot();
        assert_eq!(
            after.outputs[output].since_tick, before.outputs[output].since_tick,
            "audio-only commit must not restart the picture's on-air duration"
        );
        let moves: Vec<_> = x
            .tap
            .lock()
            .unwrap()
            .moves
            .iter()
            .filter(|m| m.0 == output)
            .map(|m| m.1)
            .collect();
        assert_eq!(
            moves,
            vec![grid_ceil(x.clock.total_at(arm.tick()), AAC_FRAME_SAMPLES)]
        );
    }
}

/// A-3: a member already on its video bus carrying an audio change switches
/// that audio at the set's `T`, inside the shared decision.
#[test]
fn a_set_member_staying_on_its_video_switches_its_audio_at_t() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(3, CADENCE, open);
    let mut t = x.run(0, 4);
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready());
    let mut set = take_set(
        "salvo",
        "p",
        &[(1, src()), (2, PictureBus::Program)],
        Some(&arm),
    );
    set.members[1].audio = Some(bars_src());
    let before = x.h.snapshot();
    x.h.try_take_set(set).unwrap();
    let mut got = Vec::new();
    for _ in 0..120 {
        x.tick(t);
        clock_composes(&arm, t);
        got.extend(
            x.outcomes
                .try_iter()
                .map(|o| (o.output_index, o.tick, o.outcome, o.audio)),
        );
        t += 1;
        if got.len() >= 2 {
            break;
        }
    }
    assert_eq!(arm.state(), ArmState::Committed);
    let at = arm.tick();
    assert!(
        got.contains(&(1, at, TakeResult::Applied, Some(AudioChoice::Follow))),
        "{got:?}"
    );
    assert!(
        got.contains(&(2, at, TakeResult::Applied, Some(bars_src()))),
        "the audio member lands at T: {got:?}"
    );
    // Its crossfade was scheduled at T's grid boundary, with the set.
    let moves: Vec<u64> = x
        .tap
        .lock()
        .unwrap()
        .moves
        .iter()
        .filter(|m| m.0 == 2)
        .map(|m| m.1)
        .collect();
    assert_eq!(
        moves,
        vec![grid_ceil(x.clock.total_at(at), AAC_FRAME_SAMPLES)],
        "one fade, at T"
    );
    t = x.run(t, 6);
    let _ = t;
    assert!(x.d.binding_audio_key(2).is_some(), "on its private bus");
    assert_eq!(x.d.binding_video_key(2), Some(0), "video unchanged");
    let after = x.h.snapshot();
    assert_eq!(after.outputs[1].since_tick, at, "new picture starts at T");
    assert_eq!(
        after.outputs[2].since_tick, before.outputs[2].since_tick,
        "explicit picture stay preserves duration"
    );
}

/// A-3: when the staying member's audio cannot be prepared, the whole set is
/// refused before `T`: nothing moves and the mixer is unchanged.
#[test]
fn a_set_whose_staying_member_audio_cannot_be_prepared_is_refused_whole() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(3, CADENCE, open);
    // The private bus's encoder reports another codec configuration.
    x.r.set_audio_program_config(Some(vec![0xde, 0xad]));
    let t = x.run(0, 4);
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready());
    let mut set = take_set(
        "salvo",
        "p",
        &[(1, src()), (2, PictureBus::Program)],
        Some(&arm),
    );
    set.members[1].audio = Some(bars_src());
    x.h.try_take_set(set).unwrap();
    let mut got = Vec::new();
    let mut proposed = false;
    for t in t..t + 80 {
        x.tick(t);
        proposed |= arm.state() == ArmState::Proposed;
        clock_composes(&arm, t);
        got.extend(x.outcomes.try_iter().map(|o| (o.output_index, o.outcome)));
    }
    let refused = TakeResult::Refused(RefuseReason::EncoderNotReady);
    assert_eq!(got, vec![(1, refused), (2, refused)], "{got:?}");
    assert!(!proposed, "refused before T was proposed");
    assert_eq!(
        arm.reason(),
        Some(SetRefusal::EncoderNotReady),
        "mixer unchanged"
    );
    assert_eq!(x.d.binding_video_key(1), Some(0));
    assert!(x.d.binding_audio_key(2).is_none(), "audio unchanged");
}

/// B-1, amended by ADR-0122: adopting another principal's unheld lingering
/// key is +0. A full open queue does not refuse it, and it does not open
/// an encoder. The key keeps its holder's attribution.
#[test]
fn adopting_another_principals_linger_counts_against_the_cap() {
    let mut x = harness(5, 6, None);
    x.tick(0);
    // `q` opens cam2 on output 3, then moves away: cam2 lingers, unheld.
    let mut q_take = take("q-cam2", 3, cam2());
    q_take.principal = "q".to_owned();
    x.h.try_take(q_take).unwrap();
    let mut t = 1;
    while x.d.binding_video_key(3) == Some(0) && t < 60 {
        x.tick(t);
        t += 1;
    }
    let mut back = take("q-back", 3, PictureBus::Program);
    back.principal = "q".to_owned();
    x.h.try_take(back).unwrap();
    // `p` holds one encoder. A caller count is not a cap (ADR-0122).
    x.h.try_take(take("p1", 1, src())).unwrap();
    let start = t;
    while (x.d.binding_video_key(1) == Some(0) || x.d.binding_video_key(3) != Some(0))
        && t < start + 60
    {
        x.tick(t);
        t += 1;
    }
    x.r.fill_open_queue_for_test();
    let held = |x: &Harness, who: &str| x.r.dynamic.iter().filter(|d| d.principal == who).count();
    assert_eq!(held(&x, "p"), 1);
    assert_eq!(held(&x, "q"), 1, "q's lingering cam2");
    let keys_before = x.r.dynamic.len();
    assert!(x
        .r
        .dynamic
        .iter()
        .any(|d| d.bus == cam2() && d.linger_deadline.is_some()));
    let _ = x.results();
    x.h.try_take_set(take_set("adopt", "p", &[(4, cam2())], None))
        .unwrap();
    let mut adopted = false;
    for _ in 0..40 {
        x.tick(t);
        t += 1;
        if x.results().contains(&TakeResult::Applied) {
            adopted = true;
            break;
        }
    }
    assert!(adopted, "a full open queue does not refuse a +0 adoption");
    assert_eq!(x.r.dynamic.len(), keys_before, "no encoder opened");
    // A +0 adoption of an unheld key moves it to the adopter. A key
    // another output still subscribes is not moved; this one is unheld.
    assert_eq!(held(&x, "q"), 0, "the unheld key left q");
    assert_eq!(held(&x, "p"), 2, "p holds its own key and the adopted one");
    assert_ne!(x.d.binding_video_key(4), Some(0), "output 4 rides the key");
}

/// B-3: the handle drops the members' own id strings before the enqueue.
#[test]
fn a_queued_set_retains_no_member_id_strings() {
    let (mut r, h, _aux) = router(
        2,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let mut set = take_set(
        "salvo",
        "p",
        &[(0, PictureBus::Program), (1, PictureBus::Program)],
        None,
    );
    for m in &mut set.members {
        m.operation_id = "x".repeat(4096);
        m.principal = "y".repeat(4096);
    }
    h.try_take_set(set).unwrap();
    let Ok(RouterMsg::Set(queued)) = r.takes.try_recv() else {
        panic!("the set was queued");
    };
    for m in &queued.members {
        assert!(m.operation_id.is_empty() && m.principal.is_empty());
        assert_eq!((m.operation_id.capacity(), m.principal.capacity()), (0, 0));
    }
    let _ = &mut r;
}

/// B-2: the adapter refuses an empty, oversized or overlong-id set before it
/// converts anything (no run index lookup can be reached).
#[test]
fn the_control_adapter_bounds_a_set_before_converting_it() {
    use multiview_control::output_routing::{
        OutputRouting, OutputTakeRequest, OutputTakeSet, RoutedFeed, TakeSubmitError,
    };
    // No run at all: a bounds failure answers before the handle is read.
    let slot = output_routing_slot();
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let member = || OutputTakeRequest {
        operation_id: String::new(),
        output: "nope".into(),
        video: Some(RoutedFeed::Program),
        audio: None,
        layout: None,
        principal: String::new(),
    };
    let set = |members: Vec<OutputTakeRequest>, id: String| OutputTakeSet {
        operation_id: id,
        principal: "p".into(),
        members,
        arm: None,
    };
    assert_eq!(
        adapter.try_take_set(set(Vec::new(), "s".into())),
        Err(TakeSubmitError::Busy)
    );
    let many: Vec<_> = (0..=MAX_SET_MEMBERS).map(|_| member()).collect();
    assert_eq!(
        adapter.try_take_set(set(many, "s".into())),
        Err(TakeSubmitError::Busy)
    );
    assert_eq!(
        adapter.try_take_set(set(vec![member()], "s".repeat(MAX_TAKE_ID_BYTES + 1))),
        Err(TakeSubmitError::Busy)
    );
}

/// C-1: a concurrent producer keeps the take mailbox full while `on_tick`
/// runs; each tick drains at most one mailbox's worth, so the rest of the
/// tick (here a freshness deadline) still runs on time.
#[test]
fn a_producer_refilling_the_mailbox_never_starves_a_tick() {
    let budget = u64::try_from(TAKE_MAILBOX).unwrap();
    let total = 10 * budget;
    let (mut r, h, _aux) = router(
        2,
        6,
        Box::new(|_| Err(OpenError::Failed("never".to_owned()))),
    );
    let _outcomes = h.outcomes().unwrap();
    let mut d = dispatcher(2);
    // A take whose freshness deadline must fire on time despite the flood.
    h.try_take(take("ghost", 1, PictureBus::Source("ghost".to_owned())))
        .unwrap();
    // The producer thread refills the mailbox in lockstep with every
    // drained message (deterministic whatever the scheduling), up to `total`.
    let (go_tx, go_rx) = mpsc::sync_channel::<()>(1);
    let (ack_tx, ack_rx) = mpsc::sync_channel::<()>(1);
    let producer_h = h.clone();
    let producer = std::thread::spawn(move || {
        let mut sent = 0_u64;
        let fill = |sent: &mut u64| {
            while *sent < total
                && producer_h
                    .try_take(take(&sent.to_string(), 0, PictureBus::Program))
                    .is_ok()
            {
                *sent += 1;
            }
        };
        fill(&mut sent);
        let _ = ack_tx.send(());
        while go_rx.recv().is_ok() {
            fill(&mut sent);
            if ack_tx.send(()).is_err() {
                break;
            }
        }
        sent
    });
    ack_rx.recv().unwrap();
    r.drain_hook = Some(Box::new(move || {
        if go_tx.send(()).is_ok() {
            let _ = ack_rx.recv_timeout(std::time::Duration::from_secs(5));
        }
    }));
    let mut last = 0_u64;
    let mut per_tick = Vec::new();
    let mut refused_at = None;
    for t in 0..=TAKE_PRIME_DEADLINE_TICKS + 2 {
        r.on_tick(t, MediaTime::from_nanos(0), &mut d, &mut NoDelivery)
            .unwrap();
        per_tick.push(r.takes_drained - last);
        last = r.takes_drained;
        if refused_at.is_none() && r.outputs[1].pending.is_none() {
            refused_at = Some(t);
        }
    }
    assert!(per_tick.iter().all(|&n| n <= budget), "{per_tick:?}");
    assert_eq!(per_tick[0], budget, "the first tick met a full mailbox");
    assert_eq!(per_tick[1], budget, "and so did the next: it was refilled");
    assert_eq!(
        refused_at,
        Some(TAKE_PRIME_DEADLINE_TICKS),
        "the freshness deadline fired on time"
    );
    r.drain_hook = None;
    drop(h);
    let sent = producer.join().unwrap();
    assert!(sent > 2 * budget, "the producer kept refilling: {sent}");
}

/// Route output 2's audio to silence on its own private bus (a single
/// audio-only take), settled and bound; returns the bus's dispatcher key and
/// the next tick.
fn silence_on_private_bus(x: &mut AudioHarness) -> (usize, u64) {
    let t = x.run(0, 4);
    x.h.try_take(audio_only("silence", 2, AudioChoice::Silence))
        .unwrap();
    let (o, t) = x.until(t, "silence", 120);
    assert_eq!(o.outcome, TakeResult::Applied);
    let t = x.run(t, 8);
    let key = x.d.binding_audio_key(2).expect("on its private bus");
    assert_eq!(x.r.audio.as_ref().unwrap().private_buses(), 1);
    (key, t)
}

/// The second output arrives later, so its own fade cannot be shared. Once
/// both are settled, they must read one actual encoder and dispatcher stage.
#[test]
fn steady_aac_shares_one_worker_after_independent_fades() {
    let mut x = audio_harness(
        3,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let (first_key, t) = silence_on_private_bus(&mut x);
    x.h.try_take(audio_only("join", 1, AudioChoice::Silence))
        .unwrap();
    let (outcome, t) = x.until(t, "join", 120);
    assert_eq!(outcome.outcome, TakeResult::Applied);
    x.run(t, 16);

    assert_eq!(x.d.binding_audio_key(1), Some(first_key));
    assert_eq!(x.d.binding_audio_key(2), Some(first_key));
    assert_eq!(x.r.audio.as_ref().unwrap().private_buses(), 1);
    assert_eq!(x.r.worker_progress().len(), 1);
}

/// #151: the same settled source at two selected bit rates stays two encoders.
/// Their `AudioSpecificConfig` is equal, so only the bit rate tells them apart.
#[test]
fn steady_aac_never_joins_outputs_at_different_bit_rates() {
    let mut x = audio_harness(
        3,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    x.r.set_audio_bit_rates(&[128_000, 64_000, 128_000]);
    let (first_key, t) = silence_on_private_bus(&mut x);
    x.h.try_take(audio_only("join", 1, AudioChoice::Silence))
        .unwrap();
    let (outcome, t) = x.until(t, "join", 120);
    assert_eq!(outcome.outcome, TakeResult::Applied);
    x.run(t, 32);

    assert_eq!(x.d.binding_audio_key(2), Some(first_key));
    let other = x.d.binding_audio_key(1).expect("on its own private bus");
    assert_ne!(other, first_key);
    assert_eq!(x.r.audio.as_ref().unwrap().private_buses(), 2);
    assert_eq!(x.h.snapshot().audio.shared_joins, 0);
}

#[test]
fn steady_aac_churn_retires_only_the_final_subscriber() {
    let mut x = audio_harness(
        4,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let mut t = x.run(0, 8);
    for (output, id) in [(1, "bars-1"), (2, "bars-2"), (3, "bars-3")] {
        x.h.try_take(audio_only(id, output, bars_src())).unwrap();
        let (outcome, next) = x.until(t, id, 60);
        assert_eq!(outcome.outcome, TakeResult::Applied);
        t = x.run(next, 12);
    }
    let key = x.d.binding_audio_key(3).unwrap();
    assert_eq!(x.r.worker_progress().len(), 1);
    for output in 1..=3 {
        assert_eq!(x.d.binding_audio_key(output), Some(key));
    }
    let compare_from = i64::try_from(x.clock.total_at(t)).unwrap();
    t = x.run(t, 10);
    let compare_to = i64::try_from(x.clock.total_at(t - 4)).unwrap();
    let common = |o| {
        x.audio_packets(o)
            .into_iter()
            .filter(|p| (compare_from..compare_to).contains(&p.dts().unwrap()))
            .map(|p| (p.pts(), p.dts(), p.payload().unwrap().to_vec()))
            .collect::<Vec<_>>()
    };
    assert_ne!(common(1).len(), 0);
    assert_eq!(common(1), common(2));
    assert_eq!(common(1), common(3));

    for n in 0..12 {
        let output = n % 2 + 1;
        for choice in [AudioChoice::Silence, bars_src()] {
            x.h.try_take(audio_only("churn", output, choice.clone()))
                .unwrap();
            let (outcome, next) = x.until(t, "churn", 60);
            assert_eq!(outcome.outcome, TakeResult::Applied);
            t = x.run(next, 9);
            assert_eq!(x.d.binding_audio_key(3), Some(key));
            assert_eq!(
                x.d.binding_audio_key(output) == Some(key),
                choice == bars_src()
            );
            assert!(x.r.worker_progress().len() <= 2);
        }
    }
    for output in 1..=3 {
        x.h.try_take(audio_only("leave", output, AudioChoice::Program))
            .unwrap();
        let (outcome, next) = x.until(t, "leave", 60);
        assert_eq!(outcome.outcome, TakeResult::Applied);
        t = x.run(next, 12);
        assert_eq!(x.d.binding_audio_key(output), None);
        assert_eq!(x.d.is_audio_key_failed(key), output == 3);
    }
    assert!(x.r.worker_progress().is_empty());
    for output in 0..=3 {
        assert_pts_step(&x.audio_pts(output), "NTSC shared-bus churn");
    }
}

#[test]
fn steady_aac_worker_failure_does_not_touch_an_incompatible_feed() {
    let mut x = audio_harness(
        4,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let mut t = x.run(0, 8);
    x.h.try_take(audio_only("unlike", 3, bars_src())).unwrap();
    let (unlike, next) = x.until(t, "unlike", 60);
    assert_eq!(unlike.outcome, TakeResult::Applied);
    t = x.run(next, 8);
    let unlike = x.d.binding_audio_key(3).unwrap();
    let panic = Arc::new(AtomicBool::new(false));
    let trigger = Arc::clone(&panic);
    x.r.set_audio_worker_hook(Arc::new(move |_| {
        assert!(
            !trigger.load(Ordering::Acquire),
            "injected steady worker fault"
        );
    }));
    for output in 1..=2 {
        x.h.try_take(audio_only("join", output, AudioChoice::Silence))
            .unwrap();
        let (outcome, next) = x.until(t, "join", 60);
        assert_eq!(outcome.outcome, TakeResult::Applied);
        t = x.run(next, 12);
    }
    let key = x.d.binding_audio_key(1).unwrap();
    assert_eq!(x.d.binding_audio_key(2), Some(key));
    assert_ne!(key, unlike);
    assert_eq!(x.r.worker_progress().len(), 2);
    let failed = x.r.audio.as_ref().unwrap().counters().failed;

    panic.store(true, Ordering::Release);
    let t = x.run(t, 15);
    assert_eq!(x.r.audio.as_ref().unwrap().counters().failed, failed + 1);
    assert_eq!(x.d.binding_audio_key(1), None);
    assert_eq!(x.d.binding_audio_key(2), None);
    assert_eq!(x.d.binding_audio_key(3), Some(unlike));
    assert!(x.d.is_audio_key_failed(key));
    assert_pts_step(&x.audio_pts(0), "program through shared failure");
    assert_pts_step(&x.audio_pts(3), "unlike feed through shared failure");
    panic.store(false, Ordering::Release);
    x.run(t, 90);
    assert_eq!(x.h.snapshot().outputs[1].audio, "none");
    assert_eq!(x.h.snapshot().outputs[2].audio, "none");
    assert!(x.d.binding_audio_key(1).is_some());
    assert_eq!(x.d.binding_audio_key(1), x.d.binding_audio_key(2));
    assert_eq!(x.d.binding_audio_key(3), Some(unlike));
    for output in [1, 2] {
        assert_pts_step(&x.audio_pts(output), "failed subscriber through recovery");
        let mut decoder = multiview_ffmpeg::decode_stream::StreamAudioDecoder::from_aac_config(
            &[0x11, 0x90],
            48_000,
            2,
            multiview_core::time::Rational::new(1, 48_000),
        )
        .unwrap();
        let packets = x.audio_packets(output);
        for packet in &packets[packets.len() - 8..] {
            let pcm = decoder.decode_interleaved(packet).unwrap();
            assert_eq!(pcm.len(), 2048);
            assert!(
                pcm.iter().all(|s| s.abs() < 1e-5),
                "recovered Silence decodes as silence"
            );
        }
    }
    assert_eq!(x.h.snapshot().audio.retry_pending, 0);
    assert!(x.h.snapshot().audio.retry_recovered >= 2);
}

fn saturate_audio(d: &mut RenditionDispatcher) -> Vec<usize> {
    let mut filler = Vec::new();
    while let Ok((key, _)) = d.add_audio_key() {
        filler.push(key);
    }
    assert_ne!(filler.len(), 0);
    filler
}

#[test]
fn steady_aac_operator_take_refuses_without_fade_capacity() {
    let mut x = audio_harness(
        4,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    let (key, mut t) = silence_on_private_bus(&mut x);
    for output in [1, 3] {
        x.h.try_take(audio_only("join", output, AudioChoice::Silence))
            .unwrap();
        let (outcome, next) = x.until(t, "join", 60);
        assert_eq!(outcome.outcome, TakeResult::Applied);
        t = x.run(next, 12);
        assert_eq!(x.d.binding_audio_key(output), Some(key));
    }
    let filler = saturate_audio(&mut x.d);
    let opened = x.r.audio.as_ref().unwrap().counters().opened;
    x.h.try_take(audio_only("direct", 1, AudioChoice::Program))
        .unwrap();
    let (outcome, next) = x.until(t, "direct", 30);
    assert!(matches!(outcome.outcome, TakeResult::Refused(_)));
    assert_eq!(x.d.binding_audio_key(1), Some(key));
    assert_eq!(x.d.binding_audio_key(2), Some(key));
    assert_eq!(x.d.binding_audio_key(3), Some(key));
    t = next;

    let mut set = take_set(
        "set-program",
        "p",
        &[(2, PictureBus::Program), (0, PictureBus::Program)],
        None,
    );
    set.members[0].audio = Some(AudioChoice::Program);
    x.h.try_take_set(set).unwrap();
    t = x.run(t, 40);
    assert_eq!(x.d.binding_audio_key(2), Some(key));
    assert_eq!(x.d.binding_audio_key(3), Some(key));
    assert_eq!(x.r.audio.as_ref().unwrap().counters().opened, opened);
    assert_eq!(
        x.r.audio
            .as_ref()
            .unwrap()
            .counters()
            .emergency_program_cuts,
        0
    );
    x.d.retire_audio_key(filler[0]).unwrap();
    for output in [1, 2] {
        x.h.try_take(audio_only("fade", output, AudioChoice::Program))
            .unwrap();
        let (outcome, next) = x.until(t, "fade", 45);
        assert_eq!(outcome.outcome, TakeResult::Applied);
        t = x.run(next, 15);
        assert_eq!(x.d.binding_audio_key(output), None);
    }
    assert!(
        x.h.snapshot().outputs[3].private_audio,
        "last subscriber reclaims the encoder"
    );

    x.h.try_take(audio_only("exclusive", 3, bars_src()))
        .unwrap();
    let (outcome, next) = x.until(t, "exclusive", 30);
    assert_eq!(outcome.outcome, TakeResult::Applied);
    x.run(next, 10);
    assert_eq!(x.d.binding_audio_key(3), Some(key));
    assert_eq!(x.r.audio.as_ref().unwrap().counters().opened, opened + 2);
    for output in 0..=3 {
        assert_pts_step(&x.audio_pts(output), "Program exit at capacity");
    }
}

#[test]
fn steady_aac_noop_set_releases_the_private_reservation() {
    let mut x = audio_harness(3, NTSC, Box::new(|_| Err("no video".into())));
    let (key, t) = silence_on_private_bus(&mut x);
    let mut set = take_set(
        "no-op",
        "p",
        &[(2, PictureBus::Program), (0, PictureBus::Program)],
        None,
    );
    set.members[0].audio = Some(AudioChoice::Silence);
    x.h.try_take_set(set).unwrap();
    let t = x.run(t, 20);
    assert!(x
        .outcomes
        .try_iter()
        .any(|o| o.output_index == 2 && o.outcome == TakeResult::Applied));
    x.h.try_take(audio_only("join", 1, AudioChoice::Silence))
        .unwrap();
    let (_, t) = x.until(t, "join", 60);
    x.run(t, 15);
    assert_eq!(x.d.binding_audio_key(1), Some(key));
    assert_eq!(x.d.binding_audio_key(2), Some(key));
    assert_eq!(x.r.worker_progress().len(), 1);
}

#[test]
fn steady_aac_moving_set_refuses_at_capacity_then_applies_with_a_reserved_fade() {
    let mut x = audio_harness(
        4,
        CADENCE,
        Box::new(|_| {
            Ok(Box::new(FakeEnc {
                forced: false,
                encoded: Arc::new(AtomicUsize::new(0)),
            }))
        }),
    );
    let (key, t) = silence_on_private_bus(&mut x);
    x.h.try_take(audio_only("join", 1, AudioChoice::Silence))
        .unwrap();
    let (_, t) = x.until(t, "join", 60);
    let mut t = x.run(t, 12);
    assert_eq!(x.d.binding_audio_key(1), Some(key));
    let filler = saturate_audio(&mut x.d);
    for (n, capacity) in [false, true].into_iter().enumerate() {
        if capacity {
            x.d.retire_audio_key(filler[0]).unwrap();
        }
        let op = format!("moving-{n}");
        let mut set = take_set(&op, "p", &[(1, src()), (3, src())], None);
        set.members[0].audio = Some(AudioChoice::Program);
        set.members[1].audio = Some(AudioChoice::Program);
        x.h.try_take_set(set).unwrap();
        t = x.run(t, 70);
        let outcomes: Vec<_> = x
            .outcomes
            .try_iter()
            .filter(|o| o.operation_id == op)
            .collect();
        assert_eq!(outcomes.len(), 2, "{outcomes:?}");
        if capacity {
            assert!(
                outcomes.iter().all(|o| o.outcome == TakeResult::Applied),
                "{outcomes:?}"
            );
            assert_eq!(outcomes[0].tick, outcomes[1].tick);
            assert_eq!(x.d.binding_audio_key(1), None);
        } else {
            assert!(
                outcomes
                    .iter()
                    .all(|o| matches!(o.outcome, TakeResult::Refused(_))),
                "{outcomes:?}"
            );
            assert_eq!(x.h.snapshot().outputs[3].bus, "program");
            assert_eq!(x.d.binding_audio_key(1), Some(key));
        }
        assert_eq!(x.d.binding_audio_key(2), Some(key));
    }
    assert_eq!(x.h.snapshot().audio.emergency_program_cuts, 0);
    assert_pts_step(&x.audio_pts(1), "moving atomic set with a reserved fade");
}

#[test]
fn steady_aac_retries_incompatible_layout_edit_after_capacity_returns() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        Ok(Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        }))
    });
    let mut x = audio_harness(3, CADENCE, open);
    let (key, mut t) = silence_on_private_bus(&mut x);
    x.h.try_take(take(
        "layout",
        1,
        layout_bus_with_audio("L", multiview_config::LayoutAudio::None),
    ))
    .unwrap();
    let drive = |x: &mut AudioHarness, t: &mut u64, n| {
        for _ in 0..n {
            x.compose_layouts(*t);
            x.tick(*t);
            *t += 1;
        }
    };
    drive(&mut x, &mut t, 45);
    assert_eq!(x.d.binding_audio_key(1), Some(key));
    let filler = saturate_audio(&mut x.d);
    let PictureBus::Layout(edited) =
        layout_bus_with_audio("L", multiview_config::LayoutAudio::Source("bars".into()))
    else {
        panic!("layout fixture must yield a layout bus");
    };
    x.h.try_layout_change(crate::output_routing::LayoutChange::Edited(edited))
        .unwrap();
    drive(&mut x, &mut t, 40);
    assert_eq!(x.d.binding_audio_key(1), Some(key));
    assert_eq!(x.h.snapshot().audio.retry_attempts, 1);
    assert_eq!(x.h.snapshot().audio.retry_pending, 1);
    x.d.retire_audio_key(filler[0]).unwrap();
    drive(&mut x, &mut t, 70);
    assert_eq!(x.h.snapshot().outputs[1].audio, "src:bars");
    assert_eq!(x.d.binding_audio_key(1), Some(filler[0]));
    assert_eq!(x.d.binding_audio_key(2), Some(key));
    assert_eq!(x.h.snapshot().audio.retry_pending, 0);
    assert_eq!(x.h.snapshot().audio.retry_recovered, 1);
    let attempts = x.h.snapshot().audio.retry_attempts;
    drive(&mut x, &mut t, 140);
    assert_eq!(
        x.h.snapshot().audio.retry_attempts,
        attempts,
        "success never rearms recovery"
    );
    assert_pts_step(&x.audio_pts(1), "retry after stage became available");
    assert_pts_step(&x.audio_pts(2), "peer through incompatible layout edit");
}

#[test]
fn steady_aac_layout_drop_and_aux_failure_exit_at_capacity() {
    use crate::output_routing::LayoutChange;
    for drop_layout in [true, false] {
        let encoded = Arc::new(AtomicUsize::new(0));
        let open: OpenFn = Box::new(move |_| {
            Ok(Box::new(FakeEnc {
                forced: false,
                encoded: Arc::clone(&encoded),
            }))
        });
        let mut x = audio_harness(3, CADENCE, open);
        let (key, mut t) = silence_on_private_bus(&mut x);
        let layout = layout_bus_with_audio("L", multiview_config::LayoutAudio::None);
        x.h.try_take(take("follow-layout", 1, layout)).unwrap();
        for _ in 0..45 {
            x.compose_layouts(t);
            x.tick(t);
            t += 1;
        }
        assert_eq!(x.d.binding_audio_key(1), Some(key));
        assert_eq!(x.h.snapshot().outputs[1].bus, "aux:L");
        let _filler = saturate_audio(&mut x.d);
        if drop_layout {
            x.h.try_layout_change(LayoutChange::Removed {
                id: "L".into(),
                revision: crate::output_routing::next_layout_revision(),
            })
            .unwrap();
        } else {
            x.r.aux.failed.store(true, Ordering::Release);
        }
        x.run(t, 40);
        assert_eq!(x.h.snapshot().outputs[1].bus, "program");
        assert_eq!(x.h.snapshot().outputs[1].audio, "program");
        assert_eq!(x.d.binding_audio_key(1), None);
        assert_eq!(x.d.binding_audio_key(2), Some(key));
        assert_eq!(x.h.snapshot().audio.emergency_program_cuts, 1);
        assert_pts_step(&x.audio_pts(2), "peer through layout loss");
    }
}

#[test]
fn steady_aac_panic_during_gated_emergency_exit_keeps_follow() {
    let mut x = audio_harness(
        3,
        CADENCE,
        Box::new(|_| {
            Ok(Box::new(FakeEnc {
                forced: false,
                encoded: Arc::new(AtomicUsize::new(0)),
            }))
        }),
    );
    let panic = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&panic);
    x.r.set_audio_worker_hook(Arc::new(move |_| {
        assert!(!flag.load(Ordering::Acquire), "injected panic");
    }));
    let (key, mut t) = silence_on_private_bus(&mut x);
    let layout = layout_bus_with_audio("L", multiview_config::LayoutAudio::None);
    x.h.try_take(take("layout", 1, layout.clone())).unwrap();
    for _ in 0..45 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
    }
    assert_eq!(x.d.binding_audio_key(1), Some(key));
    let _filler = saturate_audio(&mut x.d);
    let feed = x.r.feed_key(1, &layout);
    let failed = x.h.snapshot().audio.failed;
    x.r.fall_back_feed(&feed, t, &mut x.d);
    assert_eq!(
        x.d.binding_audio_key(1),
        Some(key),
        "cut awaits the next video window"
    );
    panic.store(true, Ordering::Release);
    t = x.run(t, 8);
    panic.store(false, Ordering::Release);
    x.run(t, 95);
    assert!(
        x.h.snapshot().audio.failed > failed,
        "the shared worker actually failed"
    );
    assert_eq!(x.h.snapshot().outputs[1].audio_choice, "follow");
    assert_eq!(x.h.snapshot().outputs[1].audio, "program");
    assert_eq!(x.d.binding_audio_key(1), None);
    assert!(x.outcomes.try_iter().any(
        |o| o.output_index == 1 && o.outcome == TakeResult::Fallback(FallbackReason::AuxFailed)
    ));
    assert_eq!(x.h.snapshot().outputs[2].audio, "none");
    assert_pts_step(&x.audio_pts(1), "failed output through emergency splice");
}

#[test]
fn steady_aac_refused_take_cannot_cancel_in_flight_layout_emergency_exit() {
    for combined in [false, true] {
        let mut x = audio_harness(
            3,
            CADENCE,
            Box::new(|_| {
                Ok(Box::new(FakeEnc {
                    forced: false,
                    encoded: Arc::new(AtomicUsize::new(0)),
                }))
            }),
        );
        let (key, mut t) = silence_on_private_bus(&mut x);
        let layout = layout_bus_with_audio("L", multiview_config::LayoutAudio::None);
        x.h.try_take(take("layout", 1, layout)).unwrap();
        for _ in 0..45 {
            x.compose_layouts(t);
            x.tick(t);
            t += 1;
        }
        assert_eq!(x.d.binding_audio_key(1), Some(key));
        let _filler = saturate_audio(&mut x.d);
        x.r.drop_layout("L", t, &mut x.d);
        assert_eq!(
            x.d.binding_audio_key(1),
            Some(key),
            "emergency exit is still gated"
        );
        let attempted = if combined {
            let mut take = take("bars", 1, src());
            take.audio = Some(bars_src());
            take
        } else {
            audio_only("bars", 1, bars_src())
        };
        x.h.try_take(attempted).unwrap();
        let (outcome, next) = x.until(t, "bars", 50);
        assert!(matches!(outcome.outcome, TakeResult::Refused(_)));
        x.run(next, 70);
        assert_eq!(x.h.snapshot().outputs[1].bus, "program");
        assert_eq!(x.h.snapshot().outputs[1].audio_choice, "follow");
        assert_eq!(x.h.snapshot().outputs[1].audio, "program");
        assert_eq!(x.d.binding_audio_key(1), None);
        assert_eq!(x.d.binding_audio_key(2), Some(key));
        assert_eq!(x.h.snapshot().audio.emergency_program_cuts, 1);
        for output in [1, 2] {
            assert_pts_step(&x.audio_pts(output), "refusal during gated layout drop");
        }
    }
}

fn warming_audio_video_take(x: &mut AudioHarness, mut tick: u64) -> (usize, u64) {
    for _ in 0..25 {
        x.compose_layouts(tick);
        x.tick(tick);
        tick += 1;
        if let Some(Phase::Warming { key, .. }) = x.r.outputs[1].pending.as_ref().map(|p| p.phase) {
            return (key, tick);
        }
    }
    panic!("new video encoder never warmed");
}

#[test]
fn steady_aac_warming_rechecks_audio_after_layout_drop() {
    let mut x = audio_harness(
        3,
        CADENCE,
        Box::new(|_| {
            Ok(Box::new(FakeEnc {
                forced: false,
                encoded: Arc::new(AtomicUsize::new(0)),
            }))
        }),
    );
    let (key, mut t) = silence_on_private_bus(&mut x);
    x.h.try_take(take(
        "layout",
        1,
        layout_bus_with_audio("L", multiview_config::LayoutAudio::None),
    ))
    .unwrap();
    for _ in 0..45 {
        x.compose_layouts(t);
        x.tick(t);
        t += 1;
    }
    assert_eq!(x.d.binding_audio_key(1), Some(key));
    let _full = saturate_audio(&mut x.d);
    let mut request = take("warming", 1, src());
    request.audio = Some(AudioChoice::Silence);
    x.h.try_take(request).unwrap();
    let (video, t) = warming_audio_video_take(&mut x, t);
    x.r.drop_layout("L", t, &mut x.d);
    x.r.dynamic
        .iter_mut()
        .find(|d| d.key == video)
        .unwrap()
        .seen_event = true;
    let (outcome, t) = x.until(t, "warming", 50);
    assert!(matches!(outcome.outcome, TakeResult::Refused(_)));
    x.run(t, 30);
    assert_eq!(x.h.snapshot().outputs[1].bus, "program");
    assert_eq!(x.h.snapshot().outputs[1].audio_choice, "follow");
    assert_eq!(x.h.snapshot().outputs[1].audio, "program");
    assert_ne!(x.d.video_slot_key(1), Some(video));
    assert_eq!(x.d.binding_audio_key(2), Some(key));
    for output in [1, 2] {
        assert_pts_step(&x.audio_pts(output), "layout dropped during warming");
    }
}

#[test]
fn steady_aac_warming_refuses_after_reserved_worker_fails_and_slot_is_taken() {
    let mut x = audio_harness(
        3,
        CADENCE,
        Box::new(|_| {
            Ok(Box::new(FakeEnc {
                forced: false,
                encoded: Arc::new(AtomicUsize::new(0)),
            }))
        }),
    );
    let error = Arc::new(AtomicBool::new(false));
    x.r.audio.as_mut().unwrap().encode_error = Some(Arc::clone(&error));
    let mut request = take("warming", 1, src());
    request.audio = Some(AudioChoice::Silence);
    x.h.try_take(request).unwrap();
    let (video, t) = warming_audio_video_take(&mut x, 0);
    let failed = x.r.audio.as_ref().unwrap().counters().failed;
    error.store(true, Ordering::Release);
    for t in t..t + 3 {
        let block = x.block(t, prog);
        x.r.feed_audio(t, &block, &[], &[], &mut x.d);
        settle_workers(&x.r, SETTLE_BOUND);
    }
    assert!(x.r.audio.as_ref().unwrap().counters().failed > failed);
    let _full = saturate_audio(&mut x.d);
    error.store(false, Ordering::Release);
    x.r.dynamic
        .iter_mut()
        .find(|d| d.key == video)
        .unwrap()
        .seen_event = true;
    let (outcome, t) = x.until(t + 3, "warming", 50);
    assert!(matches!(outcome.outcome, TakeResult::Refused(_)));
    x.run(t, 15);
    assert_eq!(x.h.snapshot().outputs[1].bus, "program");
    assert_eq!(x.h.snapshot().outputs[1].audio_choice, "follow");
    assert_ne!(x.d.video_slot_key(1), Some(video));
}

#[test]
fn steady_aac_refused_video_preserves_unrelated_silence_recovery() {
    let mut x = audio_harness(
        3,
        CADENCE,
        Box::new(|_| {
            Ok(Box::new(GatedEnc {
                forced: false,
                no_keys: Arc::new(AtomicBool::new(true)),
            }))
        }),
    );
    let error = Arc::new(AtomicBool::new(false));
    x.r.audio.as_mut().unwrap().encode_error = Some(Arc::clone(&error));
    let (key, t) = silence_on_private_bus(&mut x);
    x.h.try_take(audio_only("join", 1, AudioChoice::Silence))
        .unwrap();
    let (_, t) = x.until(t, "join", 60);
    let t = x.run(t, 12);
    assert_eq!(x.d.binding_audio_key(1), Some(key));
    error.store(true, Ordering::Release);
    let t = x.run(t, 5);
    assert_eq!(x.d.binding_audio_key(1), None);
    assert_eq!(x.h.snapshot().audio.retry_pending, 2);
    let mut request = take("refused", 1, src());
    request.audio = Some(AudioChoice::Program);
    x.h.try_take(request).unwrap();
    let (outcome, t) = x.until(t, "refused", 70);
    assert!(matches!(outcome.outcome, TakeResult::Refused(_)));
    assert_eq!(x.h.snapshot().outputs[1].audio_choice, "none");
    assert_eq!(x.h.snapshot().audio.retry_pending, 2);
    error.store(false, Ordering::Release);
    x.run(t, 150);
    assert_eq!(x.h.snapshot().outputs[1].audio, "none");
    assert_eq!(x.d.binding_audio_key(1), x.d.binding_audio_key(2));
    assert!(x.d.binding_audio_key(1).is_some());
    assert_pts_step(&x.audio_pts(1), "refusal during unrelated recovery");
}

#[test]
fn steady_aac_queue_full_retries_without_waiting_for_the_stalled_worker() {
    let mut x = audio_harness(3, NTSC, Box::new(|_| Err("no video".into())));
    let stall = Arc::new(AtomicBool::new(false));
    let worker = Arc::clone(&stall);
    x.r.set_audio_worker_hook(Arc::new(move |_| {
        while worker.load(Ordering::Acquire) {
            std::thread::park_timeout(std::time::Duration::from_millis(1));
        }
    }));
    let (key, t) = silence_on_private_bus(&mut x);
    x.h.try_take(audio_only("join", 1, AudioChoice::Silence))
        .unwrap();
    let (_, t) = x.until(t, "join", 60);
    let t = x.run(t, 12);
    assert_eq!(x.d.binding_audio_key(1), Some(key));
    let failed = x.r.audio.as_ref().unwrap().counters().failed;
    x.settle = std::time::Duration::ZERO;
    stall.store(true, Ordering::Release);
    let t = x.run(
        t,
        u64::try_from(crate::routing_audio::PRIVATE_AUDIO_QUEUE).unwrap() + 5,
    );
    stall.store(false, Ordering::Release);
    assert_eq!(x.r.audio.as_ref().unwrap().counters().failed, failed + 1);
    assert_eq!(x.d.binding_audio_key(1), None);
    assert_eq!(x.d.binding_audio_key(2), None);
    x.settle = SETTLE_BOUND;
    x.run(t, 60);
    assert!(x.d.binding_audio_key(1).is_some());
    assert_eq!(x.d.binding_audio_key(1), x.d.binding_audio_key(2));
    assert_eq!(x.h.snapshot().outputs[1].audio, "none");
    assert_eq!(x.h.snapshot().outputs[2].audio, "none");
    assert_pts_step(&x.audio_pts(0), "program through full PCM queue");
    for output in [1, 2] {
        assert_pts_step(
            &x.audio_pts(output),
            "failed subscriber through full PCM queue",
        );
    }
}

#[test]
fn steady_aac_program_audio_capacity_blocks_combined_and_atomic_video() {
    let mut x = audio_harness(
        4,
        CADENCE,
        Box::new(|_| {
            Ok(Box::new(FakeEnc {
                forced: false,
                encoded: Arc::new(AtomicUsize::new(0)),
            }))
        }),
    );
    let t = x.run(0, 8);
    let _filler = saturate_audio(&mut x.d);
    let original_video = [x.d.video_slot_key(1), x.d.video_slot_key(2)];
    let mut combined = take("combined", 1, src());
    combined.audio = Some(bars_src());
    x.h.try_take(combined).unwrap();
    let (outcome, t) = x.until(t, "combined", 60);
    assert!(matches!(outcome.outcome, TakeResult::Refused(_)));
    assert_eq!(x.d.video_slot_key(1), original_video[0]);
    let mut set = take_set("atomic", "p", &[(1, src()), (2, src())], None);
    set.members[0].audio = Some(bars_src());
    set.members[1].audio = Some(AudioChoice::Program);
    x.h.try_take_set(set).unwrap();
    x.run(t, 70);
    let outcomes: Vec<_> = x
        .outcomes
        .try_iter()
        .filter(|o| o.operation_id == "atomic")
        .collect();
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes
        .iter()
        .all(|o| matches!(o.outcome, TakeResult::Refused(_))));
    for output in [1, 2] {
        assert_eq!(x.d.video_slot_key(output), original_video[output - 1]);
        assert_eq!(x.h.snapshot().outputs[output].bus, "program");
        assert_eq!(x.d.binding_audio_key(output), None);
        assert_pts_step(&x.audio_pts(output), "audio-capacity refusal");
    }
}

#[test]
fn steady_aac_encode_error_retries_with_a_bounded_permanent_failure_rate() {
    let mut x = audio_harness(3, NTSC, Box::new(|_| Err("no video".into())));
    let error = Arc::new(AtomicBool::new(false));
    x.r.audio.as_mut().unwrap().encode_error = Some(Arc::clone(&error));
    let (key, t) = silence_on_private_bus(&mut x);
    x.h.try_take(audio_only("join", 1, AudioChoice::Silence))
        .unwrap();
    let (_, t) = x.until(t, "join", 60);
    let t = x.run(t, 12);
    assert_eq!(x.d.binding_audio_key(1), Some(key));
    error.store(true, Ordering::Release);
    let failed = x.h.snapshot().audio.failed;
    let t = x.run(t, 400);
    let audio = x.h.snapshot().audio;
    assert_eq!(audio.retry_pending, 2);
    assert!((6..=8).contains(&audio.retry_attempts), "{audio:?}");
    assert_eq!(audio.retry_recovered, 0);
    assert!(audio.failed > failed);
    // Attempts are due at 30, 90, 210, 450, 930 and 1890 ticks. The
    // next delay stays capped at 960 rather than doubling to 1920.
    for tick in t..t + 1500 {
        x.tick(tick);
        let (count, cap) = x.r.audio.as_ref().unwrap().audio_thread_count();
        assert!(count <= cap, "{count} AAC threads exceed hard cap {cap}");
    }
    let t = t + 1500;
    let audio = x.h.snapshot().audio;
    assert_eq!(audio.retry_attempts, 12, "{audio:?}");
    assert_eq!(audio.retry_pending, 2);
    assert_eq!(audio.retry_recovered, 0);
    error.store(false, Ordering::Release);
    x.run(t, 980);
    assert_eq!(x.h.snapshot().audio.retry_pending, 0);
    for output in [1, 2] {
        assert_eq!(x.h.snapshot().outputs[output].audio, "none");
        assert_pts_step(
            &x.audio_pts(output),
            "subscriber through persistent encoder errors",
        );
    }
}

/// A-4: a set member staying on its video whose output already reads a
/// private bus (silence) and whose audio changes (to `bars`) switches at
/// T's grid boundary through a staged bus; the old bus never carries
/// `bars`, and closes once the staged bus is on air.
#[test]
fn a_staying_member_on_a_private_bus_switches_through_a_staged_bus_at_t() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(3, CADENCE, open);
    let (old_key, mut t) = silence_on_private_bus(&mut x);
    let set_start = x.clock.total_at(t);
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready());
    let mut set = take_set(
        "salvo",
        "p",
        &[(1, src()), (2, PictureBus::Program)],
        Some(&arm),
    );
    set.members[1].audio = Some(bars_src());
    x.h.try_take_set(set).unwrap();
    let mut got = Vec::new();
    for _ in 0..120 {
        x.tick(t);
        clock_composes(&arm, t);
        got.extend(
            x.outcomes
                .try_iter()
                .map(|o| (o.output_index, o.tick, o.outcome, o.audio)),
        );
        t += 1;
        if got.len() >= 2 {
            break;
        }
    }
    assert_eq!(arm.state(), ArmState::Committed);
    let at = arm.tick();
    let g = grid_ceil(x.clock.total_at(at), AAC_FRAME_SAMPLES);
    assert!(
        got.contains(&(1, at, TakeResult::Applied, Some(AudioChoice::Follow))),
        "{got:?}"
    );
    assert!(
        got.contains(&(2, at, TakeResult::Applied, Some(bars_src()))),
        "{got:?}"
    );
    t = x.run(t, 8);
    let _ = t;
    // The slot reads a new bus; the old one closed: one bus again.
    let new_key = x.d.binding_audio_key(2).expect("on a private bus");
    assert_ne!(new_key, old_key, "moved onto the staged bus");
    assert!(x.d.is_audio_key_failed(old_key), "the old bus closed");
    let audio = x.r.audio.as_ref().unwrap();
    // Output 2's old bus closed; output 1 (moved to `src`) runs its own.
    assert_eq!(audio.private_buses(), 2, "one bus per output");
    assert!(audio.has_private_bus(1) && audio.has_private_bus(2));
    assert_eq!(audio.choice(2), bars_src());
    let late = x.clock.total_at(t - 3);
    let tap = x.tap.lock().unwrap();
    // The bus on air until T only ever carried silence.
    for (_, start, pcm) in tap.private.iter().filter(|p| p.0 == 2) {
        if *start >= set_start && *start < g {
            assert!(pcm.iter().all(|v| *v == 0.0), "old bus at {start}");
        }
    }
    // One fade for the first take, one at T's grid boundary on the staged
    // bus (silence -> bars).
    let fades: Vec<u64> = tap.fades.iter().filter(|f| f.0 == 2).map(|f| f.1).collect();
    assert_eq!(fades.len(), 2, "{fades:?}");
    assert_eq!(fades[1], g, "the fade lands at T's grid boundary");
    // The staged bus carried silence before G.
    let mut staged_before_g = 0;
    for (_, start, pcm) in tap.staged.iter().filter(|s| s.0 == 2) {
        for (i, v) in pcm.chunks(2).enumerate() {
            if start + u64::try_from(i).unwrap() < g {
                staged_before_g += 1;
                assert_eq!(v[0], 0.0, "staged bus before G");
            }
        }
    }
    assert!(staged_before_g >= 2048, "the staged bus warmed before G");
    // Long after T the output's bus carries bars only.
    let mut bars_seen = 0;
    for (_, start, pcm) in tap.private.iter().filter(|p| p.0 == 2 && p.1 >= late) {
        for (i, v) in pcm.chunks(2).enumerate() {
            let n = start + u64::try_from(i).unwrap();
            assert!((v[0] - bars(n)).abs() < 1e-6, "bars at {n}");
            bars_seen += 1;
        }
    }
    assert!(bars_seen > 1024, "bars fed on the promoted bus");
}

/// A-4: the same set REJECTED at its decision (the mixer never commits T):
/// the output's audio stays silence on the bus it reads (no `bars` sample
/// ever encoded into it), every member is refused, the staged bus closed and
/// the choice restored.
#[test]
fn a_rejected_set_never_switches_a_staying_members_private_bus_audio() {
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(3, CADENCE, open);
    let (old_key, mut t) = silence_on_private_bus(&mut x);
    let set_start = x.clock.total_at(t);
    let arm = Arc::new(SetArm::new());
    assert!(arm.switcher_ready());
    let mut set = take_set(
        "salvo",
        "p",
        &[(1, src()), (2, PictureBus::Program)],
        Some(&arm),
    );
    set.members[1].audio = Some(bars_src());
    x.h.try_take_set(set).unwrap();
    let mut got = Vec::new();
    let mut proposed = None;
    for _ in 0..120 {
        x.tick(t);
        // The switcher never composes T: the dispatcher's decision refuses.
        if arm.state() == ArmState::Proposed {
            proposed = Some(arm.tick());
        }
        got.extend(x.outcomes.try_iter().map(|o| (o.output_index, o.outcome)));
        t += 1;
        if got.len() >= 2 {
            break;
        }
    }
    let at = proposed.expect("T was proposed");
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(
        got.iter().all(|(_, r)| matches!(r, TakeResult::Refused(_))),
        "{got:?}"
    );
    t = x.run(t, 8);
    let _ = t;
    assert_eq!(x.d.binding_audio_key(2), Some(old_key), "the old bus stays");
    assert_eq!(x.d.binding_video_key(1), Some(0));
    let audio = x.r.audio.as_ref().unwrap();
    // Output 1's refused bus closed too: only output 2's old bus remains.
    assert_eq!(audio.private_buses(), 1, "the staged bus closed");
    assert!(audio.has_private_bus(2));
    assert_eq!(audio.choice(2), AudioChoice::Silence, "choice restored");
    let tap = x.tap.lock().unwrap();
    let g = grid_ceil(x.clock.total_at(at), AAC_FRAME_SAMPLES);
    let fed_after_g: usize = tap
        .private
        .iter()
        .filter(|p| p.0 == 2 && p.1 >= g)
        .map(|p| p.2.len())
        .sum();
    assert!(fed_after_g > 4096, "the old bus kept running past G");
    for (_, start, pcm) in tap.private.iter().filter(|p| p.0 == 2 && p.1 >= set_start) {
        assert!(
            pcm.iter().all(|v| *v == 0.0),
            "no bars sample ever reached the bus on air (block at {start})"
        );
    }
}

/// Review H3(a), router first: a `keyer_set` handler running inside the
/// router's drain (after the Clean take was admitted, before the routing
/// snapshot shows it pending) cannot reserve its first DSK, because the
/// router took the Clean reservation at the admission point. Never both.
#[test]
fn a_dsk_reserved_inside_the_drain_loses_to_the_admitted_clean_take() {
    let (mut x, _seen) = ptr_harness(2);
    x.tick(0);
    let gate = multiview_engine::clean_gate::CleanDskGate::new();
    x.r.set_clean_gate(Arc::clone(&gate));
    let h = x.h.clone().with_clean_gate(Arc::clone(&gate));
    let won = Arc::new(Mutex::new(None));
    let (g, w, h2) = (Arc::clone(&gate), Arc::clone(&won), h.clone());
    x.r.drain_hook = Some(Box::new(move || {
        // The snapshot the old check read: no Clean pending yet.
        let stale = h2.snapshot().outputs.iter().all(|o| o.pending.is_none());
        *w.lock().unwrap() = Some((stale, g.try_reserve_dsk()));
    }));
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    x.tick(1);
    x.r.drain_hook = None;
    let (stale, dsk) = won.lock().unwrap().take().unwrap();
    assert!(stale, "the handler ran before the snapshot showed the take");
    assert!(
        dsk.is_none(),
        "the first DSK reserved under an admitted Clean take"
    );
    assert!(x.r.outputs[1].pending.is_some(), "the Clean take proceeds");
    assert!(!h.dsk_defined());
}

/// Review H3(a), DSK first: a DSK reserved before the drain refuses the
/// Clean take there; once that reservation drops (its `keyer_set` refused),
/// the router's tick reconcile has left nothing held, and a new Clean take is
/// admitted. A Clean take's reservation is released when it is refused or
/// superseded, never leaked.
#[test]
fn a_reserved_dsk_refuses_clean_at_the_drain_and_releases_cleanly() {
    let (mut x, _seen) = ptr_harness(2);
    x.tick(0);
    let gate = multiview_engine::clean_gate::CleanDskGate::new();
    x.r.set_clean_gate(Arc::clone(&gate));
    let dsk = gate.try_reserve_dsk().unwrap();
    x.h.try_take(take("c", 1, PictureBus::Clean)).unwrap();
    x.tick(1);
    assert_eq!(
        x.results(),
        vec![TakeResult::Refused(RefuseReason::Unroutable)]
    );
    assert_eq!(gate.clean_reservations(), 0);
    drop(dsk);
    x.h.try_take(take("c2", 1, PictureBus::Clean)).unwrap();
    x.tick(2);
    assert_eq!(
        gate.clean_reservations(),
        1,
        "the pending Clean take holds one"
    );
    assert!(gate.try_reserve_dsk().is_none());
    // Superseded by a Program take: the reservation goes at the reconcile.
    x.h.try_take(take("p", 1, PictureBus::Program)).unwrap();
    x.tick(3);
    assert_eq!(gate.clean_reservations(), 0);
    assert!(gate.try_reserve_dsk().is_some());
}

/// #469 (a): a source routed to an output as a bare feed is published for
/// the decoders (at the canvas: no output format) from the take until its
/// feed closes after the linger, and the Program-only router publishes none.
#[test]
fn a_direct_source_route_publishes_source_sizing_until_it_closes() {
    let mut x = harness(2, 6, None);
    let sizing = crate::display_size::source_sizing_slot();
    x.r.aux.source_sizing = Some(Arc::clone(&sizing));
    for t in 0..3 {
        x.tick(t);
    }
    assert!(sizing.load().is_empty(), "nothing routed");
    x.h.try_take(take("a", 1, src())).unwrap();
    let mut now = 3;
    let mut applied = false;
    while !applied {
        x.tick(now);
        applied = x
            .outcomes
            .try_iter()
            .any(|o| o.outcome == TakeResult::Applied);
        now += 1;
        assert!(now < 3 + OPEN_DEADLINE_TICKS, "applied within the deadline");
    }
    assert_eq!(
        *sizing.load(),
        vec![(Arc::<str>::from("cam"), (u32::MAX, u32::MAX))],
        "the routed source sizes at the canvas"
    );
    let published = sizing.load();
    x.tick(now);
    assert!(
        Arc::ptr_eq(&published, &sizing.load()),
        "no republish without a feed change"
    );
    x.h.try_take(take("b", 1, PictureBus::Program)).unwrap();
    for t in now + 1..now + 40 + LINGER_TICKS + 2 {
        x.tick(t);
    }
    assert!(sizing.load().is_empty(), "un-routed: no sizing left");
}

/// #308 review C1: snapshot publication (on the bake consumer, every tick
/// while an output is pending) rebuilds the per-principal holdings only
/// when one changed: ticks with unchanged holdings rebuild nothing and
/// republish the same `Arc` (no allocation). The readback stays right
/// across a key's create, its adoption by another principal and its
/// retirement (and every test build checks the cache against a fresh scan
/// on each publication).
#[test]
fn principal_holdings_are_rebuilt_only_when_they_change() {
    let mut x = harness(5, 6, None);
    x.tick(0);
    let rebuilds = |x: &Harness| x.r.holdings_rebuilds;
    let held = |x: &Harness| (*x.h.snapshot().principals_held).clone();
    // Idle ticks: nothing changes, nothing is rebuilt.
    let idle = rebuilds(&x);
    for t in 1..20 {
        x.tick(t);
    }
    assert_eq!(rebuilds(&x), idle, "idle ticks rebuild nothing");
    // Create: `q` opens cam on output 3.
    let mut q_take = take("q-cam", 3, src());
    q_take.principal = "q".to_owned();
    x.h.try_take(q_take).unwrap();
    let mut t = 20;
    let mut pending_ticks = 0;
    while x.d.binding_video_key(3) == Some(0) && t < 80 {
        x.tick(t);
        pending_ticks += 1;
        t += 1;
    }
    assert!(pending_ticks > 3, "the take was pending for several ticks");
    let during = rebuilds(&x) - idle;
    assert!(
        during < pending_ticks,
        "rebuilt {during} times over {pending_ticks} pending ticks"
    );
    assert_eq!(held(&x), vec![("q".to_owned(), 1)], "created");
    // Unchanged holdings while the output keeps publishing: same Arc.
    let before = rebuilds(&x);
    let published = x.h.snapshot().principals_held.clone();
    for _ in 0..10 {
        x.tick(t);
        // The publication itself, as a pending output runs it every tick.
        x.r.publish_snapshot_at(t);
        t += 1;
    }
    assert_eq!(
        rebuilds(&x),
        before,
        "unchanged publications rebuild nothing"
    );
    assert!(Arc::ptr_eq(&published, &x.h.snapshot().principals_held));
    // `q` moves away: cam lingers, still charged to `q`.
    let mut back = take("q-back", 3, PictureBus::Program);
    back.principal = "q".to_owned();
    x.h.try_take(back).unwrap();
    let start = t;
    while x.d.binding_video_key(3) != Some(0) && t < start + 60 {
        x.tick(t);
        t += 1;
    }
    assert_eq!(held(&x), vec![("q".to_owned(), 1)], "lingering, q's");
    // Adopt: `p` re-takes the lingering cam key onto output 3; the
    // rebind re-attributes it to `p` at once (the move itself is then
    // refused in this harness, which does not feed an unsubscribed key,
    // and the key lingers again, still `p`'s).
    let _ = x.results();
    x.h.try_take(take("p-adopt", 3, src())).unwrap();
    x.tick(t);
    t += 1;
    assert_eq!(held(&x), vec![("p".to_owned(), 1)], "re-attributed to p");
    let start = t;
    while x.outcomes.try_iter().next().is_none() && t < start + OPEN_DEADLINE_TICKS {
        x.tick(t);
        t += 1;
    }
    assert_eq!(held(&x), vec![("p".to_owned(), 1)], "still p's");
    // Retire: the linger closes the key.
    for _ in 0..=LINGER_TICKS + 1 {
        x.tick(t);
        t += 1;
    }
    assert_eq!(x.h.snapshot().dynamic_encoders_live, 0, "retired");
    assert!(held(&x).is_empty(), "nothing held after the retire");
    let after = rebuilds(&x);
    for _ in 0..10 {
        x.tick(t);
        x.r.publish_snapshot_at(t);
        t += 1;
    }
    assert_eq!(rebuilds(&x), after, "idle again: nothing rebuilt");
}

/// #308 review B2: the adapter's encoder identity is the router's sharing
/// key: equal for two outputs with the same feed, format and settings;
/// different for other encoder settings or another feed format.
#[test]
fn the_encoder_identity_includes_the_output_settings_and_format() {
    use multiview_control::output_routing::{OutputRouting, RoutedFeed};
    let x = harness(4, 6, None);
    let out = |id: &str, settings: usize, feed_format| RunOutput {
        id: Some(id.into()),
        settings,
        feed_format,
        base_format: None,
        routable: true,
        program_audio: true,
        audio_capability: multiview_config::OutputAudioCapability::new(
            multiview_config::TrackDelivery::None,
            multiview_config::TrackCapacity::AtMost(0),
        ),
        codec_name: String::new(),
    };
    let h = x.h.clone().with_outputs(vec![
        out("a", 0, None),
        out("b", 0, None),
        out("c", 1, None),
        out("d", 0, Some(vertical_format())),
    ]);
    let slot = output_routing_slot();
    slot.store(Some(Arc::new(h)));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(Arc::clone(&slot));
    let cam = RoutedFeed::Source("cam".into());
    let id = |o: &str| adapter.encoder_identity(o, &cam).expect("known output");
    assert_eq!(id("a"), id("b"), "same feed, format and settings share");
    assert_ne!(id("a"), id("c"), "other encoder settings: another encoder");
    assert_ne!(id("a"), id("d"), "other feed format: another encoder");
    assert_eq!(adapter.encoder_identity("nope", &cam), None);
}

#[path = "output_routing_passthrough_tests.rs"]
mod passthrough;

/// What the control plane registers for a take onto `bus` (its video).
fn video_content_of(bus: &PictureBus) -> String {
    let body = match bus {
        PictureBus::Layout(layout) => Some(layout.body.as_ref()),
        _ => None,
    };
    multiview_control::cast_streams::identity::video_content(&bus.as_str(), body)
}

/// How the re-take after the fallback is made (see [`retake_after_fallback`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Retake {
    /// A plain take the control plane registered for its own operation id.
    Registered,
    /// A plain take with no per-operation registration, though an equal
    /// identity is still in the shared request log (stale or another take's).
    Unregistered,
    /// A boot take (the engine re-applying the persisted choice).
    Boot,
    /// A one-member set onto the same layout.
    Set,
}

/// The components of `labels` now engine-minted.
fn minted_of(
    labels: &multiview_control::cast_streams::identity::OutputLabels,
) -> Vec<multiview_control::cast_streams::identity::Component> {
    labels
        .current()
        .into_iter()
        .filter(|(_, id)| id & multiview_control::cast_streams::identity::ENGINE_MINTED != 0)
        .map(|(c, _)| c)
        .collect()
}

/// mda001 2026-12-07 (cast-1 lost MoQ/WebRTC for good): output 1 on a layout
/// whose audio is one source loses its private audio bus to an unrequested
/// fallback (a wedged worker; on air a stalled consumer) and carries the
/// program mix; the real cast labeller mints Video and Audio. Then `how`
/// re-takes the SAME layout with no audio in the take. Returns whether the
/// output carries the layout's audio again and the components still minted.
#[allow(clippy::too_many_lines)]
// reason: one scenario (take, fallback, re-take) checked end to end on the
// router and the real cast labeller; splitting it hides the sequence.
fn retake_after_fallback(
    how: Retake,
) -> (
    String,
    Vec<multiview_control::cast_streams::identity::Component>,
) {
    use multiview_config::LayoutAudio;
    use multiview_control::cast_streams::identity::{identity, Component, OutputLabels};
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(2, CADENCE, open);
    // The real cast labeller over output 1 (as the bake consumer runs it).
    let labels = Arc::new(OutputLabels::new());
    let mut labeller = crate::cast_output::CastLabeller::new(
        &[crate::cast_output::CastOutputEntry {
            id: "cast-1".into(),
            dir: std::path::PathBuf::new(),
            gate: Arc::new(crate::cast_output::CastGate::new()),
            width: 16,
            height: 16,
            fps: CADENCE,
            codec: String::new(),
            epoch: multiview_output::SharedEpoch::default(),
            labels: Arc::clone(&labels),
            index: 1,
            tracks: vec![("commentary".into(), "bars".into())],
        }],
        &["commentary".to_owned()],
    );
    let track_inputs: Arc<Vec<String>> = Arc::new(vec!["bars".to_owned()]);
    // Invariant #1: the one label pass of a tick on which nothing it reads
    // moved (clean, minted or re-cleared alike) must not touch the heap.
    let mut last = None;
    let (mut steady_clean, mut steady_minted) = (0_u32, 0_u32);
    let mut step = |x: &mut AudioHarness, t: &mut u64| {
        x.compose_layouts(*t);
        x.tick(*t);
        let now = (
            x.r.cast_unrequested(1),
            x.r.cast_requested(1).0,
            x.r.cast_video_fingerprint(1),
            x.r.cast_audio_fingerprint(1),
        );
        if last.replace(now) == Some(now) {
            let was_minted = !minted_of(&labels).is_empty();
            let used = allocation_counter::measure(|| {
                labeller.label(&x.r, *t, &|_| None, &track_inputs);
            });
            assert_eq!(used.count_total, 0, "steady-state allocation at tick {t}");
            if was_minted {
                steady_minted += 1;
            } else {
                steady_clean += 1;
            }
        } else {
            labeller.label(&x.r, *t, &|_| None, &track_inputs);
        }
        *t += 1;
    };
    let wedged = Arc::new(AtomicBool::new(false));
    let wedge = Arc::clone(&wedged);
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let wait = Arc::new(Mutex::new(wait));
    x.r.set_audio_worker_hook(Arc::new(move |_job| {
        if wedge.load(Ordering::Acquire) {
            let _ = wait.lock().unwrap().recv();
        }
    }));
    let bus = layout_bus_with_audio("L", LayoutAudio::Source("bars".into()));
    let video_id = identity(&Component::Video, &video_content_of(&bus));
    let audio_id = identity(&Component::Audio, "src:bars");
    let registered = [(Component::Video, video_id), (Component::Audio, audio_id)];
    let mut t = x.run(0, 3);
    labels.expect(&[video_id, audio_id]);
    labels.expect_for_op("to-layout", &registered);
    x.h.try_take(take("to-layout", 1, bus.clone())).unwrap();
    let mut applied = false;
    for _ in 0..80 {
        step(&mut x, &mut t);
        if x.outcomes
            .try_iter()
            .any(|o| o.operation_id == "to-layout" && o.outcome == TakeResult::Applied)
        {
            applied = true;
            break;
        }
    }
    assert!(applied, "the layout take applied");
    for _ in 0..10 {
        step(&mut x, &mut t);
    }
    assert_eq!(x.h.snapshot().outputs[1].audio, "src:bars");
    assert_eq!(minted_of(&labels), Vec::<Component>::new(), "requested");
    let (requested, _) = x.r.cast_requested(1);
    let unrequested = x.r.cast_unrequested(1);
    // The bus fails by itself: an unrequested change back to the mix.
    x.settle = std::time::Duration::ZERO;
    wedged.store(true, Ordering::Release);
    for _ in 0..40 {
        step(&mut x, &mut t);
        if x.h.snapshot().audio_buses_live == 0 {
            break;
        }
    }
    assert_eq!(x.h.snapshot().audio_buses_live, 0, "the bus failed");
    assert!(x.r.cast_unrequested(1) > unrequested, "counted unrequested");
    for _ in 0..4 {
        step(&mut x, &mut t);
    }
    assert_eq!(x.h.snapshot().outputs[1].audio, "program", "fell back");
    assert!(
        minted_of(&labels).contains(&Component::Audio),
        "the fallback is engine-minted: {:?}",
        minted_of(&labels)
    );
    // The worker recovers; the same layout is taken again, no audio.
    wedged.store(false, Ordering::Release);
    drop(release);
    x.settle = SETTLE_BOUND;
    // Every case leaves equal identities in the shared request log (the
    // first take's, and here one more): only a registration for the applied
    // operation itself may clear a minted label.
    labels.expect(&[video_id, audio_id]);
    let op = match how {
        Retake::Registered => {
            labels.expect_for_op("again", &registered);
            x.h.try_take(take("again", 1, bus)).unwrap();
            "again".to_owned()
        }
        Retake::Unregistered => {
            x.h.try_take(take("again", 1, bus)).unwrap();
            "again".to_owned()
        }
        Retake::Boot => {
            let op = format!("{}cast-1", crate::output_routing::BOOT_TAKE_PREFIX);
            x.h.try_take(OutputTake {
                principal: crate::output_routing::BOOT_PRINCIPAL.to_owned(),
                ..take(&op, 1, bus)
            })
            .unwrap();
            op
        }
        Retake::Set => {
            x.h.try_take_set(take_set("again", "p", &[(1, bus)], None))
                .unwrap();
            "again".to_owned()
        }
    };
    let mut again = None;
    for _ in 0..120 {
        step(&mut x, &mut t);
        if let Some(o) = x.outcomes.try_iter().find(|o| o.operation_id == op) {
            again = Some(o.outcome);
            break;
        }
    }
    assert_eq!(again, Some(TakeResult::Applied), "{how:?}");
    for _ in 0..20 {
        step(&mut x, &mut t);
    }
    assert_eq!(x.h.snapshot().outputs[1].bus, "aux:L");
    if how != Retake::Boot {
        assert!(x.r.cast_requested(1).0 > requested, "counted: {how:?}");
    }
    assert!(steady_minted > 0, "measured while minted");
    assert!(steady_clean > 0, "measured while clean");
    (x.h.snapshot().outputs[1].audio.clone(), minted_of(&labels))
}

/// The fix: a registered re-take restores the layout's audio AND re-labels
/// every component the fallback minted (MoQ/WebRTC clearance returns).
#[test]
fn a_registered_re_take_restores_audio_and_clearance_after_a_fallback() {
    let (audio, minted) = retake_after_fallback(Retake::Registered);
    assert_eq!(audio, "src:bars", "the re-take restored the layout's audio");
    assert!(minted.is_empty(), "re-labelled: {minted:?}");
}

/// Chaos (invariant #1): a control-plane writer stalls while holding the
/// labels' writer lock. The bake consumer keeps labelling every tick (the
/// first pass and steady state) without waiting on it.
#[test]
fn labelling_never_waits_on_a_stalled_control_plane_writer() {
    use multiview_control::cast_streams::identity::OutputLabels;
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(2, CADENCE, open);
    let labels = Arc::new(OutputLabels::new());
    let mut labeller = crate::cast_output::CastLabeller::new(
        &[crate::cast_output::CastOutputEntry {
            id: "cast-1".into(),
            dir: std::path::PathBuf::new(),
            gate: Arc::new(crate::cast_output::CastGate::new()),
            width: 16,
            height: 16,
            fps: CADENCE,
            codec: String::new(),
            epoch: multiview_output::SharedEpoch::default(),
            labels: Arc::clone(&labels),
            index: 1,
            tracks: Vec::new(),
        }],
        &[],
    );
    let inputs: Arc<Vec<String>> = Arc::new(Vec::new());
    let start = x.run(0, 3);
    let (held, is_held) = std::sync::mpsc::channel::<()>();
    let (done, wait_done) = std::sync::mpsc::channel::<()>();
    let stalled = {
        let labels = Arc::clone(&labels);
        std::thread::spawn(move || {
            labels.with_writers_stalled(|| {
                held.send(()).unwrap();
                // Released early only so a regression fails, not hangs.
                wait_done
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .is_ok()
            })
        })
    };
    is_held.recv().unwrap();
    for t in start..start + 200 {
        // A first pass, then steady state.
        labeller.label(&x.r, t, &|_| None, &inputs);
    }
    done.send(()).unwrap();
    assert!(
        stalled.join().unwrap(),
        "labelling finished while the writer lock was held"
    );
    assert_eq!(labels.labelled_through(), start + 199);
}

/// Several outcomes between two label passes (and before the first) are all
/// published, with the latest reason.
#[test]
fn every_unrequested_change_between_label_passes_is_published() {
    use multiview_control::cast_streams::identity::{OutputLabels, UnrequestedReason};
    let encoded = Arc::new(AtomicUsize::new(0));
    let open: OpenFn = Box::new(move |_| {
        let enc: Box<dyn LiveEncoder> = Box::new(FakeEnc {
            forced: false,
            encoded: Arc::clone(&encoded),
        });
        Ok(enc)
    });
    let mut x = audio_harness(2, CADENCE, open);
    let labels = Arc::new(OutputLabels::new());
    let mut labeller = crate::cast_output::CastLabeller::new(
        &[crate::cast_output::CastOutputEntry {
            id: "cast-1".into(),
            dir: std::path::PathBuf::new(),
            gate: Arc::new(crate::cast_output::CastGate::new()),
            width: 16,
            height: 16,
            fps: CADENCE,
            codec: String::new(),
            epoch: multiview_output::SharedEpoch::default(),
            labels: Arc::clone(&labels),
            index: 1,
            tracks: Vec::new(),
        }],
        &[],
    );
    let inputs: Arc<Vec<String>> = Arc::new(Vec::new());
    let t = x.run(0, 3);
    x.r.count_unrequested(1, UnrequestedReason::KeyMove);
    x.r.count_unrequested(1, UnrequestedReason::Fallback);
    labeller.label(&x.r, t, &|_| None, &inputs);
    assert_eq!(labels.unrequested(), (2, Some(UnrequestedReason::Fallback)));
    x.r.count_unrequested(1, UnrequestedReason::Fallback);
    x.r.count_unrequested(1, UnrequestedReason::KeyMove);
    x.r.count_unrequested(1, UnrequestedReason::AudioFallback);
    labeller.label(&x.r, t + 1, &|_| None, &inputs);
    let all = (5, Some(UnrequestedReason::AudioFallback));
    assert_eq!(labels.unrequested(), all);
    labeller.label(&x.r, t + 2, &|_| None, &inputs);
    assert_eq!(labels.unrequested(), all, "published once");
}

/// Cross-vendor review R1/R2: an applied take the control plane did not
/// register for its own operation id never clears a minted label, though an
/// equal identity sits in the shared request log; nor does a boot take.
/// A set re-take restores the audio (review R3) but is not registered per
/// operation, so it leaves the labels minted too (fails closed: HLS).
#[test]
fn an_unregistered_boot_or_set_re_take_never_clears_a_minted_label() {
    for how in [Retake::Unregistered, Retake::Boot, Retake::Set] {
        let (audio, minted) = retake_after_fallback(how);
        assert_eq!(audio, "src:bars", "{how:?} restored the layout's audio");
        assert!(!minted.is_empty(), "{how:?} must not clear: {minted:?}");
    }
}

/// #1070 review F1: a mix-minus return output (return 0, excluding `bars`)
/// that gets a private bus never carries the excluded source by any route.
/// Its Program, before, during and after a take and on the way back to its
/// shared stage, is its return (`prog`), never the program (`prog + bars`);
/// an explicit `Source(bars)` choice is silence. Every private-bus sample is
/// checked, crossfades included.
#[test]
fn a_return_output_never_carries_its_excluded_source_through_a_take() {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    x.with_return = true;
    x.r.set_audio_mix_minus(1, 0, vec!["bars".to_owned()]);
    let mut t = x.run(0, 12);
    for (op, choice) in [
        ("to-bars", bars_src()),
        ("to-program", AudioChoice::Program),
        ("to-silence", AudioChoice::Silence),
        ("to-follow", AudioChoice::Follow),
    ] {
        x.h.try_take(audio_only(op, 1, choice.clone())).unwrap();
        let (o, next) = x.until(t, op, 60);
        assert_eq!(o.outcome, TakeResult::Applied, "{op}: {o:?}");
        t = x.run(next, 15);
    }
    // Long enough to return to the shared (return) stage and close.
    x.run(t, 20);
    let pcm = x.private_left(1);
    assert!(
        pcm.len() > 20_000,
        "the private bus carried audio: {}",
        pcm.len()
    );
    // Every choice here is the return (`prog`), silence, or an equal-power
    // fade between them, so each sample is `g·prog(n)` with 0 <= g <= 1. Any
    // `bars` (0.5 at 1 kHz) breaks that: |v| <= |prog(n)| fails wherever
    // prog is small and bars is not.
    let mut worst = 0.0_f32;
    let mut probed = 0;
    for (&n, &v) in &pcm {
        let excess = v.abs() - prog(n).abs();
        worst = worst.max(excess);
        if prog(n).abs() < 0.01 && bars(n).abs() > 0.3 {
            probed += 1;
        }
        assert!(
            excess <= 1e-6,
            "sample {n}: {v} exceeds the return {} (bars {}): the excluded source leaked",
            prog(n),
            bars(n)
        );
    }
    eprintln!("max |v| - |return|: {worst}; {probed} samples where only bars could sound");
    assert!(
        probed > 100,
        "the probe covered quiet-return samples: {probed}"
    );
    assert_eq!(
        x.r.audio.as_ref().unwrap().private_buses(),
        0,
        "returned to its stage"
    );
}

/// #1070 follow-up (operator visibility): a return output that carries a
/// source its mix-minus excludes is silent, and the readback says so
/// (`audio_silenced: excluded:<id>`) instead of only `src:<id>`. A missing
/// return bus is `no_return`. Leaving the excluded source clears it.
#[test]
fn a_silenced_return_output_reports_why() {
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    x.with_return = true;
    x.r.set_audio_mix_minus(1, 0, vec!["bars".to_owned()]);
    let mut t = x.run(0, 12);
    let silenced = |x: &AudioHarness| x.h.snapshot().outputs[1].audio_silenced.clone();
    assert_eq!(silenced(&x), None, "its return carries audio");
    assert_eq!(x.h.snapshot().outputs[0].audio_silenced, None);

    x.h.try_take(audio_only("to-bars", 1, bars_src())).unwrap();
    let (o, next) = x.until(t, "to-bars", 60);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    t = x.run(next, 5);
    assert_eq!(x.h.snapshot().outputs[1].audio, "src:bars");
    assert_eq!(silenced(&x).as_deref(), Some("excluded:bars"));

    x.h.try_take(audio_only("to-program", 1, AudioChoice::Program))
        .unwrap();
    let (o, next) = x.until(t, "to-program", 60);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    t = x.run(next, 5);
    assert_eq!(silenced(&x), None, "back on its return");

    // The return bus goes missing: the output fails closed and says why.
    x.with_return = false;
    x.run(t, 3);
    assert_eq!(silenced(&x).as_deref(), Some("no_return"));
}

/// #1070 follow-up (tally): a return output that its mix-minus silences does
/// not make the source its `audio` names heard: it carries silence. The
/// outgoing end of a fade still counts while the fade lands. Through a real
/// return output, the control adapter and `routed_outputs`.
#[test]
fn a_silenced_return_output_does_not_count_its_source_as_heard() {
    use multiview_control::output_routing::OutputRouting;
    use multiview_control::source_tally::{routed_outputs, StoredCells, NOT_IN_LIBRARY};
    let mut x = audio_harness(
        2,
        NTSC,
        Box::new(|_| Err(OpenError::Failed("no video".to_owned()))),
    );
    x.with_return = true;
    let slot = output_routing_slot();
    let outputs = ["a", "b"].map(|id| RunOutput {
        id: Some(id.to_owned()),
        settings: 0,
        feed_format: None,
        base_format: None,
        routable: true,
        program_audio: true,
        audio_capability: multiview_config::OutputAudioCapability::new(
            multiview_config::TrackDelivery::None,
            multiview_config::TrackCapacity::AtMost(0),
        ),
        codec_name: String::new(),
    });
    slot.store(Some(Arc::new(x.h.clone().with_outputs(outputs.into()))));
    let adapter = crate::output_routing_control::OutputRoutingAdapter::new(slot);
    let heard = |adapter: &crate::output_routing_control::OutputRoutingAdapter| {
        let live = adapter.snapshot().unwrap();
        routed_outputs(&live, None, &std::collections::BTreeMap::new(), &|_| {
            StoredCells::Unreadable(NOT_IN_LIBRARY)
        })["b"]
            .audio
            .clone()
    };
    let silenced = |x: &AudioHarness| x.h.snapshot().outputs[1].audio_silenced.clone();

    // Excluded: `b` names `src:bars`, but its return leaves bars out.
    x.r.set_audio_mix_minus(1, 0, vec!["bars".to_owned()]);
    let t = x.run(0, 12);
    x.h.try_take(audio_only("to-bars", 1, bars_src())).unwrap();
    let (o, next) = x.until(t, "to-bars", 60);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    let t = x.run(next, 12);
    assert_eq!(x.h.snapshot().outputs[1].audio, "src:bars");
    assert_eq!(silenced(&x).as_deref(), Some("excluded:bars"));
    assert!(
        !heard(&adapter).contains("bars"),
        "a silenced output does not make bars heard: {:?}",
        heard(&adapter)
    );

    // Not excluded: bars is heard on `b`.
    x.r.set_audio_mix_minus(1, 0, Vec::new());
    let t = x.run(t, 3);
    assert_eq!(silenced(&x), None);
    assert!(heard(&adapter).contains("bars"));

    // A fade from bars to Program while the return bus is missing: the
    // destination is silenced (`no_return`), but the outgoing bars is still
    // heard until the fade lands.
    x.with_return = false;
    x.h.try_take(audio_only("to-program", 1, AudioChoice::Program))
        .unwrap();
    let mut t = t;
    while silenced(&x).is_none() {
        assert!(t < 200, "the fade toward a missing return never started");
        x.tick(t);
        t += 1;
    }
    assert_eq!(silenced(&x).as_deref(), Some("no_return"));
    assert!(
        !x.h.snapshot().outputs[1].audio_settled,
        "the fade is in flight"
    );
    let snap = x.h.snapshot();
    assert_eq!(snap.outputs[1].audio_outgoing, ["src:bars"], "{snap:?}");
    assert!(
        heard(&adapter).contains("bars"),
        "the outgoing source is heard while the fade lands"
    );
    let (o, next) = x.until(t, "to-program", 60);
    assert_eq!(o.outcome, TakeResult::Applied, "{o:?}");
    x.run(next, 12);
    assert!(heard(&adapter).is_empty(), "{:?}", heard(&adapter));
}
