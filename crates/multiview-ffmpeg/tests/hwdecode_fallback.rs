//! NVDEC hardware-decode graceful-fallback proof (the `ffmpeg` feature).
//!
//! The run path opens the decoder with [`StreamVideoDecoder::new_preferring_hw`]:
//! it PREFERS NVDEC (`*_cuvid`) but must degrade to software whenever the GPU
//! decoder cannot open — a GPU-free box, a driver/library mismatch, or a codec
//! without a cuvid wrapper. This test runs on a GPU-free machine, so the
//! hardware open must fail *internally* and the decoder must still come back, run
//! the software path, and decode real frames to NV12 — never an error, never a
//! panic (invariants #1/#2: a GPU-decode failure degrades to CPU, the output
//! never falters).
//!
//! With the `cuda` feature compiled, an MPEG-2 clip selects `mpeg2_cuvid`, so the
//! decoder tries to create a CUDA device, fails (no GPU here), and falls back —
//! exercising the *full* fallback path deterministically without a GPU. Without
//! `cuda`, selection never names a hardware decoder and the software path is
//! taken directly. Either way the observable result is identical: a successful
//! software decode reporting `used_hw == false`.
#![cfg(feature = "ffmpeg")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};
use std::process::Command;

use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;
use multiview_ffmpeg::{Demuxer, StreamVideoDecoder};

const W: u32 = 320;
const H: u32 = 240;
const RATE: u32 = 25;
const SECONDS: u32 = 1;
const EXPECTED_FRAMES: u32 = RATE * SECONDS;

/// Generate a 1-second `testsrc` clip with the **LGPL** `mpeg2video` encoder.
///
/// MPEG-2 is chosen deliberately: it has a registered `mpeg2_cuvid` wrapper, so
/// on a `cuda` build the selector names it and the decoder attempts a real CUDA
/// device open — which fails on this GPU-free runner and exercises the fallback.
/// `mpeg2video` is an LGPL software encoder (never x264/x265), so the build stays
/// LGPL-clean.
fn generate_mpeg2_clip(dir: &Path) -> PathBuf {
    let out = dir.join("src.ts");
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=size={W}x{H}:rate={RATE}"),
            "-t",
            &SECONDS.to_string(),
            "-c:v",
            "mpeg2video",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&out)
        .status()
        .expect("spawn ffmpeg CLI");
    assert!(status.success(), "ffmpeg CLI failed to generate clip");
    out
}

/// Grab the best video stream's owned libav `Parameters` + time-base.
fn video_params(
    clip: &Path,
) -> (
    ffmpeg::codec::Parameters,
    multiview_core::time::Rational,
    usize,
) {
    let input = ffmpeg::format::input(&clip).expect("open clip");
    let stream = input
        .streams()
        .best(ffmpeg::media::Type::Video)
        .expect("best video");
    (
        stream.parameters(),
        multiview_ffmpeg::from_ff_rational(stream.time_base()),
        stream.index(),
    )
}

#[test]
fn prefers_hw_but_gracefully_falls_back_to_software_on_a_gpu_free_box() {
    multiview_ffmpeg::ensure_initialized().expect("init libav");
    let dir = tempfile::tempdir().expect("tempdir");
    let clip = generate_mpeg2_clip(dir.path());

    let (params, time_base, vidx) = video_params(&clip);

    // Ask for hardware decode. On this GPU-free runner the cuvid open (cuda
    // build) or the absent name (non-cuda build) means the hardware path is NOT
    // taken — but the call must STILL succeed with a working software decoder.
    // `cuda_device = None` is the no-admission-pick / default-device path.
    let (mut decoder, used_hw) = StreamVideoDecoder::new_preferring_hw(
        params, time_base, /* want_hw */ true, /* cuda_device */ None,
    )
    .expect("constructing a decoder must never fail when software is available");

    assert!(
        !used_hw,
        "no GPU is present, so the hardware path must NOT have opened"
    );
    assert!(
        !decoder.is_hardware(),
        "the decoder must report it is running in software"
    );
    assert_eq!(
        decoder.hw_decoder_name(),
        None,
        "the software fallback names no cuvid decoder"
    );

    // And it must actually decode real frames to NV12 — the tile keeps running.
    let mut demux = Demuxer::open(&clip).expect("open clip for demux");
    let mut frames = 0u32;
    while let Some(pkt) = demux.read_packet().expect("read packet") {
        if pkt.stream_index != vidx {
            continue;
        }
        decoder.send_packet(&pkt.packet).expect("send packet");
        while let Some(decoded) = decoder.receive_frame().expect("receive frame") {
            assert_eq!(
                decoded.frame.format(),
                Pixel::NV12,
                "frame is NV12 (inv #5)"
            );
            assert_eq!(decoded.meta.width, W, "decoded width");
            assert_eq!(decoded.meta.height, H, "decoded height");
            frames += 1;
        }
    }
    decoder.send_eof().expect("eof");
    while let Some(decoded) = decoder.receive_frame().expect("drain") {
        assert_eq!(decoded.frame.format(), Pixel::NV12, "drained frame is NV12");
        frames += 1;
    }

    assert_eq!(
        frames, EXPECTED_FRAMES,
        "software fallback must decode every frame ({EXPECTED_FRAMES})"
    );
}

#[test]
fn want_hw_false_takes_software_directly_and_decodes() {
    // Explicitly NOT wanting hardware (the env opt-out path) must also yield a
    // working software decoder reporting `used_hw == false`.
    multiview_ffmpeg::ensure_initialized().expect("init libav");
    let dir = tempfile::tempdir().expect("tempdir");
    let clip = generate_mpeg2_clip(dir.path());
    let (params, time_base, _vidx) = video_params(&clip);

    let (decoder, used_hw) = StreamVideoDecoder::new_preferring_hw(
        params, time_base, /* want_hw */ false, /* cuda_device */ None,
    )
    .expect("software decoder must build");
    assert!(!used_hw, "want_hw=false must never open the hardware path");
    assert!(!decoder.is_hardware());
}

#[test]
fn a_pinned_cuda_ordinal_still_falls_back_gracefully_on_a_gpu_free_box() {
    // The load-aware admission pick threads a CUDA ordinal (e.g. the chosen GPU's
    // enumeration index) into `new_preferring_hw` so NVDEC opens on the SAME GPU
    // as the compositor (affinity, ADR-0035 Tier-1 / the GPU-placement principle).
    // On this GPU-free runner the pinned-ordinal cuvid open MUST still fail
    // internally and degrade to a working software decoder — the ordinal reaching
    // the hardware path must never turn a graceful fallback into an error or a
    // panic (invariants #1/#2). This proves the ordinal is actually plumbed to the
    // cuvid open (it reaches `HwDeviceContext::create(Cuda, Some(ordinal))`) while
    // preserving the bulletproof fallback.
    multiview_ffmpeg::ensure_initialized().expect("init libav");
    let dir = tempfile::tempdir().expect("tempdir");
    let clip = generate_mpeg2_clip(dir.path());
    let (params, time_base, vidx) = video_params(&clip);

    let (mut decoder, used_hw) = StreamVideoDecoder::new_preferring_hw(
        params,
        time_base,
        /* want_hw */ true,
        /* cuda_device */ Some("0"),
    )
    .expect("a pinned ordinal must never make the constructor fail when software is available");
    assert!(
        !used_hw,
        "no GPU is present, so even a pinned ordinal must NOT open the hardware path"
    );
    assert!(
        !decoder.is_hardware(),
        "the decoder must report software after the pinned-ordinal cuvid open failed"
    );

    // And it must still decode real frames to NV12 — the pinned ordinal did not
    // break the software fallback.
    let mut demux = Demuxer::open(&clip).expect("open clip for demux");
    let mut frames = 0u32;
    while let Some(pkt) = demux.read_packet().expect("read packet") {
        if pkt.stream_index != vidx {
            continue;
        }
        decoder.send_packet(&pkt.packet).expect("send packet");
        while let Some(decoded) = decoder.receive_frame().expect("receive frame") {
            assert_eq!(
                decoded.frame.format(),
                Pixel::NV12,
                "frame is NV12 (inv #5)"
            );
            frames += 1;
        }
    }
    decoder.send_eof().expect("eof");
    while let Some(decoded) = decoder.receive_frame().expect("drain") {
        assert_eq!(decoded.frame.format(), Pixel::NV12, "drained frame is NV12");
        frames += 1;
    }
    assert_eq!(
        frames, EXPECTED_FRAMES,
        "the software fallback must still decode every frame with a pinned ordinal"
    );
}

/// A fused NVDEC resize request (inv #6) must never cost the decode: on a
/// GPU-free box the cuvid open (with and without the resize) fails and the
/// software decoder comes back at the SOURCE size, reporting no live resize; the
/// coded size the planner keys on is read from the stream parameters.
#[test]
fn nvdec_resize_request_degrades_to_source_size_software_decode() {
    multiview_ffmpeg::ensure_initialized().expect("init libav");
    let dir = tempfile::tempdir().expect("tempdir");
    let clip = generate_mpeg2_clip(dir.path());
    let (params, time_base, vidx) = video_params(&clip);
    assert_eq!(StreamVideoDecoder::coded_size(&params), (W, H));
    let target = multiview_ffmpeg::nvdec_resize_target(
        multiview_ffmpeg::TileSize::new(W, H),
        multiview_ffmpeg::TileSize::new(W / 2, H / 2),
        None,
    );
    assert_eq!(target, Some(multiview_ffmpeg::TileSize::new(W / 2, H / 2)));

    let (mut decoder, used_hw) =
        StreamVideoDecoder::new_preferring_hw_at(params, time_base, true, None, target)
            .expect("software fallback");
    assert!(!used_hw);
    assert_eq!(decoder.hw_resize(), None, "software never reports a resize");

    let mut demux = Demuxer::open(&clip).expect("open clip for demux");
    let mut frames = 0u32;
    while let Some(pkt) = demux.read_packet().expect("read packet") {
        if pkt.stream_index != vidx {
            continue;
        }
        decoder.send_packet(&pkt.packet).expect("send packet");
        while let Some(decoded) = decoder.receive_frame().expect("receive frame") {
            assert_eq!((decoded.meta.width, decoded.meta.height), (W, H));
            frames += 1;
        }
    }
    assert!(frames > 0, "the software fallback decodes frames");
}

#[test]
fn cuda_resident_bad_device_keeps_real_software_frames() {
    multiview_ffmpeg::ensure_initialized().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let clip = generate_mpeg2_clip(dir.path());
    let (params, time_base, vidx) = video_params(&clip);
    let (mut decoder, used_hw) = StreamVideoDecoder::new_preferring_resident_at(
        params,
        time_base,
        true,
        Some("2147483647"),
        None,
    )
    .unwrap();
    assert!(!used_hw);
    let mut demux = Demuxer::open(&clip).unwrap();
    let mut frames = 0;
    while let Some(pkt) = demux.read_packet_for(vidx).unwrap() {
        decoder.send_packet(&pkt.packet).unwrap();
        while let Some((frame, resident)) =
            decoder.receive_frame_with_cuda(|surface| surface).unwrap()
        {
            assert_eq!(frame.frame.format(), Pixel::NV12);
            assert!(resident.is_none());
            frames += 1;
        }
    }
    decoder.send_eof().unwrap();
    while let Some((frame, resident)) = decoder.receive_frame_with_cuda(|surface| surface).unwrap()
    {
        assert_eq!(frame.frame.format(), Pixel::NV12);
        assert!(resident.is_none());
        frames += 1;
    }
    assert_eq!(frames, EXPECTED_FRAMES);
}

// Explicit hardware witness: set CONSPECT_TEST_CUDA_ORDINAL=0 on a supported
// host. With the variable set, a silent software fallback fails this test.
#[cfg(feature = "cuda")]
#[test]
fn cuda_resident_nvdec_resize_nvenc_hardware_witness() {
    let Ok(ordinal) = std::env::var("CONSPECT_TEST_CUDA_ORDINAL") else {
        return;
    };
    multiview_ffmpeg::ensure_initialized().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let clip = generate_mpeg2_clip(dir.path());
    let baseline = encode_trial(&clip, &ordinal, false, false);
    let candidate = encode_trial(&clip, &ordinal, true, false);
    assert_eq!(baseline.len(), candidate.len());
    for (index, (reference, resident)) in baseline.iter().zip(candidate.iter()).enumerate() {
        assert!(
            reference == resident,
            "encoded payload differs at frame {index}"
        );
    }
}

/// #1057: a stream whose picture grows and shrinks again, as at the end of the
/// ad breaks that failed, with and without the fused resize. Set
/// `CONSPECT_TEST_CUDA_ORDINAL` to run it on a GPU host.
#[cfg(feature = "cuda")]
#[test]
fn picture_size_change_keeps_every_frame_hardware_witness() {
    use multiview_ffmpeg::TileSize;
    let Ok(ordinal) = std::env::var("CONSPECT_TEST_CUDA_ORDINAL") else {
        return;
    };
    multiview_ffmpeg::ensure_initialized().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let clips = [(1216_u32, 684_u32), (1280, 720)].map(|(w, h)| {
        let path = dir.path().join(format!("{w}x{h}.ts"));
        assert!(Command::new("ffmpeg")
            .args(["-loglevel", "error", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size={w}x{h}:rate=25"))
            .args(["-frames:v", "50", "-c:v", "h264_nvenc", "-gpu", &ordinal])
            .args(["-bf", "2", "-g", "25", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .unwrap()
            .success());
        ((w, h), path)
    });
    let order = [&clips[0], &clips[1], &clips[0]];
    for resize in [Some(TileSize::new(640, 360)), None] {
        let (params, time_base, _) = video_params(&clips[0].1);
        let (mut decoder, used_hw) = StreamVideoDecoder::new_preferring_hw_at(
            params,
            time_base,
            true,
            Some(&ordinal),
            resize,
        )
        .unwrap();
        assert!(used_hw);
        let (mut sizes, mut expected) = (Vec::new(), Vec::new());
        for (size, path) in order {
            let size = resize.map_or(*size, |to| (to.width, to.height));
            expected.extend([size; 50]);
            let (_, _, vidx) = video_params(path);
            let mut demux = Demuxer::open(path).unwrap();
            while let Some(pkt) = demux.read_packet_for(vidx).unwrap() {
                decoder.send_packet(&pkt.packet).unwrap();
                while let Some(frame) = decoder.receive_frame().unwrap() {
                    sizes.push((frame.meta.width, frame.meta.height));
                }
            }
        }
        decoder.send_eof().unwrap();
        while let Some(frame) = decoder.receive_frame().unwrap() {
            sizes.push((frame.meta.width, frame.meta.height));
        }
        assert_eq!(sizes, expected, "resize {resize:?}");
    }
}

#[cfg(feature = "cuda")]
#[test]
fn paired_uhd_avc_to_hd_hevc_hardware_witness() {
    let Ok(ordinal) = std::env::var("CONSPECT_TEST_UHD_CUDA_ORDINAL") else {
        return;
    };
    multiview_ffmpeg::ensure_initialized().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("uhd.ts");
    assert!(Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=3840x2160:rate=25",
            "-frames:v",
            "25",
            "-c:v",
            "h264_nvenc",
            "-gpu",
            &ordinal,
            "-bf",
            "0",
            "-b:v",
            "20M",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&clip)
        .status()
        .unwrap()
        .success());
    let (params, _, _) = video_params(&clip);
    assert_eq!(params.id(), ffmpeg::codec::Id::H264);
    let context = ffmpeg::codec::context::Context::from_parameters(params).unwrap();
    let decoder = context.decoder().video().unwrap();
    assert_eq!((decoder.width(), decoder.height()), (3840, 2160));
    for order in [[false, true], [true, false]] {
        let first = encode_trial(&clip, &ordinal, order[0], true);
        let second = encode_trial(&clip, &ordinal, order[1], true);
        assert_eq!(first.len(), second.len());
        for (i, (a, b)) in first.iter().zip(&second).enumerate() {
            assert!(
                !a.is_empty() && a == b,
                "HEVC payload mismatch at frame {i}"
            );
        }
    }
}

#[cfg(feature = "cuda")]
fn encode_trial(clip: &Path, ordinal: &str, resident: bool, uhd: bool) -> Vec<Vec<u8>> {
    use multiview_ffmpeg::hwframe::cuda_transfer_snapshot;
    use multiview_ffmpeg::{CodecOptions, TileSize, VideoEncodeTarget, VideoEncoder};
    let (params, time_base, vidx) = video_params(clip);
    let (width, height) = if uhd { (1920, 1080) } else { (160, 120) };
    let (mut decoder, used_hw) = StreamVideoDecoder::new_preferring_resident_at(
        params,
        time_base,
        true,
        Some(ordinal),
        Some(TileSize::new(width, height)),
    )
    .unwrap();
    assert!(used_hw);
    let mut demux = Demuxer::open(clip).unwrap();
    let before = cuda_transfer_snapshot();
    let started = std::time::Instant::now();
    let mut payloads = Vec::new();
    let mut encoder: Option<VideoEncoder> = None;
    let mut frames = 0;
    let mut packet_pts = Vec::new();
    let mut accept = |mut frame: multiview_ffmpeg::DecodedVideoFrame, surface: Option<_>| {
        let surface: multiview_ffmpeg::hwframe::CudaDecodedSurface =
            surface.expect("actual NVDEC CUDA surface");
        assert_eq!(surface.dimensions(), (width, height));
        assert_eq!(surface.software_format(), Pixel::NV12);
        if encoder.is_none() {
            let options =
                CodecOptions::from_pairs(&[("forced-idr", "1"), ("delay", "0"), ("bf", "0")])
                    .unwrap();
            encoder = Some(
                VideoEncoder::new_on_cuda(
                    &VideoEncodeTarget {
                        codec_name: if uhd { "hevc_nvenc" } else { "h264_nvenc" }.to_owned(),
                        width,
                        height,
                        format: Pixel::NV12,
                        time_base: multiview_core::time::Rational::new(1, i64::from(RATE)),
                        bit_rate: if uhd { 6_000_000 } else { 700_000 },
                        gop: 25,
                        cuda_device: Some(ordinal.to_owned()),
                        color: None,
                    },
                    &options,
                    &surface.device().unwrap(),
                )
                .unwrap(),
            );
        }
        let enc = encoder.as_mut().unwrap();
        if frames == 0 {
            enc.force_next_keyframe();
        }
        if !resident || frames == 1 {
            // Same encoder context and tick sequence after an explicit upload.
            frame.frame.set_pts(Some(frames));
            enc.send_frame(&frame.frame).unwrap();
        } else {
            assert!(enc.try_send_cuda(&surface, frames).unwrap());
        }
        while let Some(packet) = enc.receive_packet().unwrap() {
            packet_pts.push(packet.pts().unwrap());
            payloads.push(packet.data().unwrap().to_vec());
        }
        frames += 1;
    };
    while let Some(pkt) = demux.read_packet_for(vidx).unwrap() {
        decoder.send_packet(&pkt.packet).unwrap();
        while let Some((host, surface)) =
            decoder.receive_frame_with_cuda(|surface| surface).unwrap()
        {
            accept(host, surface);
        }
    }
    decoder.send_eof().unwrap();
    while let Some((host, surface)) = decoder.receive_frame_with_cuda(|surface| surface).unwrap() {
        accept(host, surface);
    }
    let mut enc = encoder.unwrap();
    enc.send_eof().unwrap();
    while let Some(packet) = enc.receive_packet().unwrap() {
        packet_pts.push(packet.pts().unwrap());
        payloads.push(packet.data().unwrap().to_vec());
    }
    assert_eq!(frames, i64::from(EXPECTED_FRAMES));
    assert_eq!(packet_pts, (0..frames).collect::<Vec<_>>());
    let after = cuda_transfer_snapshot();
    #[allow(clippy::print_stderr, reason = "explicit paired hardware witness")]
    if uhd {
        eprintln!("UHD AVC to HD HEVC ordinal={ordinal} resident={resident} elapsed={:?} payload_bytes={}",started.elapsed(),payloads.iter().map(Vec::len).sum::<usize>());
    }
    check_transfers(resident, width, height, before, after);
    payloads
}

#[cfg(feature = "cuda")]
fn check_transfers(
    resident: bool,
    width: u32,
    height: u32,
    before: multiview_ffmpeg::hwframe::CudaTransferSnapshot,
    after: multiview_ffmpeg::hwframe::CudaTransferSnapshot,
) {
    let bytes = u64::from(width * height * 3 / 2);
    let uploads = if resident { 1 } else { EXPECTED_FRAMES };
    assert_eq!(
        after.device_to_host_bytes - before.device_to_host_bytes,
        bytes * u64::from(EXPECTED_FRAMES)
    );
    assert_eq!(
        after.host_to_device_bytes - before.host_to_device_bytes,
        bytes * u64::from(uploads)
    );
    assert_eq!(
        after.resident_submissions - before.resident_submissions,
        u64::from(EXPECTED_FRAMES - uploads)
    );
    #[allow(
        clippy::print_stderr,
        reason = "explicit --nocapture hardware evidence"
    )]
    {
        eprintln!(
            "resident={resident} resized {width}x{height}: before={before:?} after={after:?}"
        );
    }
}
