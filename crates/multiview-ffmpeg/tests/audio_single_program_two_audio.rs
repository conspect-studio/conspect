//! A single-program source with several audio streams (an HLS audio rendition
//! group, language / description tracks) must stay on its pinned audio stream:
//! another stream's burst is not a move (weather-channel flipped 1<->2 ~70 times
//! per 3 h). Only a stream that has vanished for a long media time is replaced.
#![cfg(feature = "ffmpeg")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;

use multiview_ffmpeg::AudioFileDecoder;

const RATE: u32 = 48_000;

#[test]
fn live_audio_ignores_a_second_audio_stream_in_one_program() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two_audio.ts");
    // Stream 1: 2 s of audio. Stream 2: 12 s of audio (same codec, one program)
    // which outlives it: an eager follow would decode ~12 s.
    let tone =
        |hz: u32, secs: u32| format!("sine=frequency={hz}:sample_rate={RATE}:duration={secs}");
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x90:rate=25:duration=12",
        ])
        .args(["-f", "lavfi", "-i", &tone(440, 2)])
        .args(["-f", "lavfi", "-i", &tone(880, 12)])
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a"])
        .args([
            "-c:v",
            "mpeg2video",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-f",
            "mpegts",
        ])
        .arg(&path)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg failed");

    let mut decoder = AudioFileDecoder::open_live(&path, RATE, 2).unwrap();
    let mut samples = 0usize;
    while let Ok(Some(block)) = decoder.next_block() {
        samples += block.frame_count();
    }
    let seconds = f64::from(u32::try_from(samples).unwrap()) / f64::from(RATE);
    assert!(
        (1.5..4.0).contains(&seconds),
        "decoded {seconds}s: must stay on stream 1's 2 s audio, not follow stream 2's 12 s"
    );
}
