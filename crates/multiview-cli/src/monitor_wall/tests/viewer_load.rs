//! In-process joins after the startup RAP, not network or player latency.
use super::*;
use crate::output_window_registry::{OutputWindowRegistry, Subscription};
use multiview_ffmpeg::{is_idr, CodecKind, NalFraming};
use std::io::Write as _;

fn fixture() -> Run {
    let source = Arc::new(multiview_framestore::TileStore::with_defaults("camera"));
    let color = ColorInfo::default().resolve_defaults(64, 36);
    source.publish(
        Nv12Image::solid(64, 36, 120, 90, 160, color).unwrap(),
        multiview_core::time::MediaTime::ZERO,
    );
    let stores = crate::live_sources::shared_stores(std::collections::HashMap::from([(
        "camera".to_owned(),
        source,
    )]));
    Run {
        publisher: None,
        config: WallConfig {
            columns: 2,
            rows: 1,
            cell_width: 160,
            cell_height: 90,
            encoder: "libx264".to_owned(),
            ..WallConfig::default()
        },
        cadence: Rational::new(25, 1),
        stores,
        geometry: crate::preview::wall_slot(),
        picture: crate::preview::wall_picture_slot(),
        generation: 0,
        cells: Vec::new(),
        live_changed: false,
        hook: None,
    }
}

#[derive(Default)]
struct Viewer {
    first: Option<(u64, Duration)>,
    pts: Vec<i64>,
}

impl Viewer {
    fn drain(&mut self, sub: &Subscription, tick: u64, joined: Instant) {
        while let Some(window) = sub.try_recv_window().unwrap() {
            for packet in window.permit.packets() {
                if self.first.is_none() {
                    assert!(is_idr(
                        packet.payload().unwrap(),
                        CodecKind::H264,
                        NalFraming::AnnexB
                    ));
                    self.first = Some((tick, joined.elapsed()));
                }
                self.pts.push(packet.pts().unwrap());
            }
        }
    }
}

fn trial<const N: usize>(reuse: bool) -> Vec<i64> {
    let mut run = fixture();
    assert!(run.refresh_cells());
    let period = run.frame_period();
    let (mut registry, factory) = OutputWindowRegistry::bare(Vec::new(), 7);
    let factory = Arc::new(factory);
    let mut canvases = Canvases::default();
    let mut render = |run: &Run| {
        if reuse {
            canvases
                .render(&run.config, &run.cells, &run.stores)
                .unwrap()
        } else {
            Arc::new(compose(&run.config, &run.cells, &run.stores).unwrap())
        }
    };
    let start = Instant::now();
    let first = render(&run);
    let mut session = run.open(factory.clone(), &first).unwrap();
    let ready = start.elapsed();
    // Consume the opening IDR before attachment. No viewer may rely on it.
    registry.pump(Instant::now());
    let scope = multiview_control::WhepScope::Output(WALL_OUTPUT_ID.to_owned());
    let binding = factory.resolve(&scope).unwrap();
    let joined = Instant::now();
    let subs: Vec<_> = (0..N)
        .map(|_| factory.subscribe(&scope, factory.generation()).unwrap())
        .collect();
    let mut viewers: [Viewer; N] = std::array::from_fn(|_| Viewer::default());
    assert_eq!(factory.slots_in_use(), N);
    let mut latest = first;
    let costs = allocation_counter::measure(|| {
        for tick in 1..=50 {
            latest = render(&run);
            Run::encode_and_offer(&mut session, &latest, period).unwrap();
            registry.pump(Instant::now());
            for (viewer, sub) in viewers.iter_mut().zip(&subs) {
                viewer.drain(sub, tick, joined);
            }
        }
    });
    assert_eq!(session.tick, 51);
    assert_eq!(factory.effective().len(), 1);
    assert_eq!(
        factory.resolve(&scope).unwrap().output_index,
        binding.output_index
    );
    let expected: Vec<i64> = (25..=50).collect();
    for viewer in &viewers {
        assert_eq!(viewer.first.unwrap().0, 25);
        assert_eq!(viewer.pts, expected);
    }
    let join_us = viewers
        .iter()
        .filter_map(|v| v.first)
        .map(|(_, d)| d.as_micros())
        .max();
    writeln!(
        std::io::stderr().lock(),
        "wall viewers={N} reuse={reuse} ready_us={} last_join_us={join_us:?} count={} bytes={}",
        ready.as_micros(),
        costs.count_total,
        costs.bytes_total
    )
    .unwrap();
    drop(session);
    registry.pump(Instant::now());
    assert!(factory.resolve(&scope).is_err());
    // Registry retirement disconnects the sender; the transport releases
    // its capacity lease when it observes end and drops its subscription.
    for sub in &subs {
        assert!(matches!(
            sub.try_recv_window(),
            Err(crate::output_window_registry::SubscribeError::ProducerEnded)
        ));
    }
    drop(subs);
    assert_eq!(factory.slots_in_use(), 0);
    viewers.into_iter().flat_map(|v| v.pts).collect()
}

// Isolate measurements in separate test processes when profiling CPU/RSS.
macro_rules! scenario {
    ($name:ident,$n:literal,$reuse:literal) => {
        #[test]
        fn $name() {
            assert_eq!(trial::<$n>($reuse).len(), 26 * $n);
        }
    };
}
scenario!(idle_fresh, 0, false);
scenario!(idle_reuse, 0, true);
scenario!(single_fresh, 1, false);
scenario!(single_reuse, 1, true);
scenario!(capacity_fresh, 16, false);
scenario!(capacity_reuse, 16, true);

#[test]
fn rejoining_mid_gop_does_not_interrupt_an_established_peer() {
    let mut run = fixture();
    assert!(run.refresh_cells());
    let period = run.frame_period();
    let (mut registry, factory) = OutputWindowRegistry::bare(Vec::new(), 7);
    let factory = Arc::new(factory);
    let first = compose(&run.config, &run.cells, &run.stores).unwrap();
    let mut session = run.open(factory.clone(), &first).unwrap();
    let scope = multiview_control::WhepScope::Output(WALL_OUTPUT_ID.to_owned());
    let attach = || factory.subscribe(&scope, factory.generation()).unwrap();
    let established = attach();
    let stalled = attach();
    let mut continuous = Viewer::default();
    let start = Instant::now();
    registry.pump(Instant::now());
    continuous.drain(&established, 0, start);
    for group in 0..16 {
        let newcomer = attach();
        let mut fresh = Viewer::default();
        for offset in 1..=25 {
            let tick = group * 25 + offset;
            Run::encode_and_offer(&mut session, &first, period).unwrap();
            registry.pump(Instant::now());
            continuous.drain(&established, tick, start);
            fresh.drain(&newcomer, tick, start);
        }
        assert_eq!(fresh.pts, [i64::try_from((group + 1) * 25).unwrap()]);
    }
    assert_eq!(continuous.pts, (0..=400).collect::<Vec<_>>());
    assert_eq!(factory.slots_in_use(), 2);
    drop(stalled);
    drop(established);
    assert_eq!(factory.slots_in_use(), 0);
}
