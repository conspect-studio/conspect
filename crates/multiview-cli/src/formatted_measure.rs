//! Paired real-codec witness. No timing threshold in CI; packet and history
//! correctness are mandatory even in the short, GPU-free version.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;
use crate::output_routing::{FormattedMeter, FormattedTap};
use multiview_compositor::pipeline::history::PictureFormat;

fn compare_packets(a: &[EncodedPacket], b: &[EncodedPacket], next: &mut i64) {
    assert_eq!(a.len(), b.len());
    for (a, b) in a.iter().zip(b) {
        assert_eq!(a.pts(), Some(*next));
        assert_eq!(
            (a.pts(), a.dts(), a.is_keyframe()),
            (b.pts(), b.dts(), b.is_keyframe())
        );
        assert_eq!(a.payload().unwrap(), b.payload().unwrap());
        *next += 1;
    }
}

#[test]
fn paired_formatted_history_encode() {
    let measure = std::env::var("CONSPECT_MEASURE_FORMATTED").as_deref() == Ok("1");
    let (width, height, ticks, warmup) = if measure {
        (1920, 1080, 120_u64, 10)
    } else {
        (160, 120, 8, 0)
    };
    let mut cfg = EncodeConfig::mpeg2(width, height);
    cfg.cadence = Rational::new(30_000, 1001);
    let worker = || {
        PipelineVideoWorker::base(
            VideoRenditionEncoder::new(&cfg).unwrap(),
            Arc::new(FormattedMeter::default()),
        )
    };
    let mut workers = [worker(), worker()];
    let mut canvas =
        Arc::new(Nv12Image::color_bars(width, height, CanvasColor::default()).unwrap());
    let format = PictureFormat {
        width,
        height,
        color: canvas.color(),
        alpha: false,
    };
    let bytes = format.bytes().unwrap();
    let tap = FormattedTap::new(&workers[1].meter);
    let readers: Vec<_> = (0..8)
        .map(|_| tap.subscribe_delay(format, 2, 4 * bytes).unwrap())
        .collect();
    let mut times = [Vec::new(), Vec::new()];
    let mut next = 0;
    for tick in 0..ticks + warmup {
        let marker = u8::try_from(tick + 16).unwrap();
        Arc::get_mut(&mut canvas).unwrap().planes_mut().0[..usize::try_from(width).unwrap() * 16]
            .fill(marker);
        let mut packets = [Vec::new(), Vec::new()];
        for i in if tick % 2 == 0 { [0, 1] } else { [1, 0] } {
            let item = BakedTick {
                tick,
                canvas: canvas.clone(),
            };
            let start = std::time::Instant::now();
            packets[i] = workers[i].encode(item).unwrap();
            let elapsed = start.elapsed();
            if tick >= warmup {
                times[i].push(elapsed);
            }
        }
        compare_packets(&packets[0], &packets[1], &mut next);
        if tick >= 2 {
            let first = readers[0].at(tick).unwrap();
            assert_eq!(first.y_plane()[0], marker - 2);
            for reader in &readers[1..] {
                assert!(Arc::ptr_eq(&first, &reader.at(tick).unwrap()));
            }
        }
    }
    compare_packets(
        &workers[0].finish().unwrap(),
        &workers[1].finish().unwrap(),
        &mut next,
    );
    assert_eq!(u64::try_from(next).unwrap(), ticks + warmup);
    let work = readers[0].work().unwrap();
    assert_eq!(
        work.copied_bytes,
        u64::try_from(bytes).unwrap() * (ticks + warmup)
    );
    assert_eq!(
        (work.reserved_bytes, work.exhausted, work.incompatible),
        (4 * bytes, 0, 0)
    );
    if measure {
        for (name, mut samples) in ["baseline", "delay8"].into_iter().zip(times) {
            samples.sort_unstable();
            let n = samples.len();
            let late = samples
                .iter()
                .filter(|t| t.as_nanos() * 30_000 > 1_001_000_000_000)
                .count();
            eprintln!("formatted {name} n={n} median={:?} p95={:?} max={:?} over_interval={late} payload={bytes}",samples[n/2],samples[(n*95).div_ceil(100)-1],samples[n-1]);
        }
    }
}
