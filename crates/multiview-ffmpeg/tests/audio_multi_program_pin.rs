//! A multi-program source (an HLS master with one program per variant, as on
//! cnn-usa) carries one audio stream per program. The rail must stay on the
//! first program's audio and never "follow" a burst from another program's
//! audio: that flipped streams hundreds of times and finally wedged the rail.
#![cfg(feature = "ffmpeg")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;

use multiview_ffmpeg::AudioFileDecoder;

const RATE: u32 = 48_000;

#[test]
fn live_audio_stays_pinned_to_the_first_program() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mp.ts");
    // Program 1: 2 s of audio. Program 2: 12 s of audio, which outlives it and
    // would trip the "audio moved" follow in an unpinned decoder.
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x90:rate=25:duration=12",
        ])
        .args([
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:sample_rate={RATE}:duration=2"),
        ])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x90:rate=25:duration=12",
        ])
        .args([
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=880:sample_rate={RATE}:duration=12"),
        ])
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:v", "-map", "3:a"])
        .args(["-c:v", "mpeg2video", "-c:a", "aac", "-ac", "2"])
        .args([
            "-program",
            "title=p1:st=0:st=1",
            "-program",
            "title=p2:st=2:st=3",
        ])
        .args(["-f", "mpegts"])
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
        "decoded {seconds}s: must stay on program 1's 2 s audio, not follow program 2's 12 s"
    );
}
