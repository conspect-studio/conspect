//! What one publish and one read cost at several window lengths (#780).
//!
//! `cargo run --release -p multiview-audio --example window_cost`
#![allow(clippy::print_stdout)]

use std::hint::black_box;
use std::time::Instant;

use multiview_audio::store::AudioStore;
use multiview_audio::{AudioBlock, AudioFormat, ChannelLayout};

const ROUNDS: u32 = 400;

fn main() -> Result<(), multiview_audio::AudioError> {
    println!("channels window_s frames append_us place_late_us read_us");
    for layout in [ChannelLayout::Stereo, ChannelLayout::FivePointOne] {
        let format = AudioFormat::new(48_000, layout);
        for seconds in [1_u32, 5, 10, 30] {
            for frames in [48_usize, 1_024, 2_400] {
                let capacity = usize::try_from(seconds).unwrap_or(1) * 48_000;
                let store = AudioStore::timeline(format, capacity);
                store.publish(&AudioBlock::silence(format, capacity))?;
                let block = AudioBlock::silence(format, frames);

                let started = Instant::now();
                for _ in 0..ROUNDS {
                    store.publish(&block)?;
                }
                let append = started.elapsed() / ROUNDS;

                store.seek_to_live_edge();
                let late = store.read_cursor() - 30_001;
                let started = Instant::now();
                for _ in 0..ROUNDS {
                    store.publish_at(late, &block)?;
                }
                let place = started.elapsed() / ROUNDS;

                let started = Instant::now();
                for _ in 0..ROUNDS {
                    black_box(store.peek(late, 1_600));
                }
                let read = started.elapsed() / ROUNDS;
                println!(
                    "{} {seconds} {frames} {:.1} {:.1} {:.1}",
                    format.channel_count(),
                    append.as_secs_f64() * 1e6,
                    place.as_secs_f64() * 1e6,
                    read.as_secs_f64() * 1e6
                );
            }
        }
    }
    Ok(())
}
