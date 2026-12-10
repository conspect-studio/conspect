//! HEVC through the Cast packager (#699): `hvc1` init segments, `CODECS`,
//! length-prefixed samples and continuity, from real libx265 parameter sets.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::Path;

use multiview_core::time::Rational;
use multiview_ffmpeg::codec_metadata::HevcDecoderConfig;
use multiview_output::hls::cast::{
    AudioUnit, CastAudioConfig, CastAudioRendition, CastPackager, CastPackagerConfig,
    CastVideoCodec, CastVideoConfig, VideoUnit,
};
use multiview_output::hls::cast_check::{check_cast_dir, CastCheckReport};
use multiview_output::hls::cmaf;

/// A real libx265 emission: VPS, SPS, PPS and one `IDR_N_LP` slice.
const RAP: &[u8] =
    include_bytes!("../../multiview-ffmpeg/test-fixtures/codec-metadata/libx265-64x64-idr.h265");

/// The NAL units of [`RAP`], in order.
fn rap_nals() -> Vec<Vec<u8>> {
    let nals: Vec<Vec<u8>> = cmaf::split_nal_units(RAP, None)
        .unwrap()
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect();
    assert_eq!(nals.len(), 4);
    nals
}

fn annex_b(nals: &[Vec<u8>]) -> Vec<u8> {
    nals.iter()
        .flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat())
        .collect()
}

fn config(dir: &Path, extradata: Option<Vec<u8>>) -> CastPackagerConfig {
    CastPackagerConfig {
        dir: dir.to_path_buf(),
        generation: 7,
        window: 10,
        target_segment_ns: 2_000_000_000,
        video: CastVideoConfig {
            codec: CastVideoCodec::Hevc,
            time_base: Rational::new(1, 30),
            width: 64,
            height: 64,
            bit_rate: Some(1_000_000),
            extradata,
        },
        audio: vec![CastAudioRendition::program(CastAudioConfig {
            time_base: Rational::new(1, 48_000),
            sample_rate: 48_000,
            channels: 2,
            bit_rate: Some(128_000),
            audio_specific_config: None,
        })],
        subtitles: Vec::new(),
        subtitle_feed: None,
        epoch: None,
        wall_anchor: None,
    }
}

/// Feed frames `range` at 30 fps with a 1 s GOP; `in_band` puts `sets` on
/// every IDR.
fn feed(
    packager: &mut CastPackager,
    range: std::ops::Range<i64>,
    sets: &[Vec<u8>],
    in_band: bool,
    next_audio: &mut i64,
) {
    let idr = rap_nals().pop().unwrap();
    for index in range {
        while *next_audio * 1024 < (index + 2) * 1600 {
            let data = [0x21_u8; 160];
            packager
                .push_audio(
                    0,
                    AudioUnit {
                        pts: *next_audio * 1024,
                        data: &data,
                    },
                )
                .unwrap();
            *next_audio += 1;
        }
        let key = index % 30 == 0;
        // AUD (type 35) ahead of every picture.
        let mut nals = vec![vec![0x46, 0x01, 0x50]];
        if key {
            if in_band {
                nals.extend_from_slice(sets);
            }
            nals.push(idr.clone());
        } else {
            // TRAIL_R (type 1).
            let mut slice = vec![0x02, 0x01];
            slice.extend_from_slice(format!("{index:016x}").as_bytes());
            nals.push(slice);
        }
        packager
            .push_video(VideoUnit {
                pts: index,
                dts: index,
                keyframe: key,
                config_changed: false,
                data: &annex_b(&nals),
            })
            .unwrap();
    }
}

fn validate(dir: &Path) -> CastCheckReport {
    let report = check_cast_dir(dir);
    assert_eq!(report.errors, Vec::<String>::new());
    report
}

fn read(dir: &Path, name: &str) -> Vec<u8> {
    std::fs::read(dir.join(name)).unwrap()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn assert_hevc_stream(dir: &Path) {
    let report = validate(dir);
    assert_eq!(report.codecs, "hvc1.1.6.L30.90,mp4a.40.2");
    assert_eq!(report.discontinuities, 0);
    let init = read(dir, "init-v-7-0.mp4");
    let record = HevcDecoderConfig::from_initial_rap(RAP)
        .unwrap()
        .description;
    let mut hvcc = u32::try_from(record.len() + 8)
        .unwrap()
        .to_be_bytes()
        .to_vec();
    hvcc.extend_from_slice(b"hvcC");
    hvcc.extend_from_slice(&record);
    assert!(contains(&init, b"hvc1") && contains(&init, &hvcc));
    assert!(!contains(&init, b"avc1") && !contains(&init, b"avcC"));

    // The first sample is the length-prefixed IDR alone: no AUD, no sets.
    let idr = rap_nals().pop().unwrap();
    let mut sample = u32::try_from(idr.len()).unwrap().to_be_bytes().to_vec();
    sample.extend_from_slice(&idr);
    let segment = read(dir, "seg-v-7-0.m4s");
    let mdat = cmaf::find_box(&segment, &[b"mdat"]).unwrap();
    assert!(mdat.starts_with(&sample));
}

#[test]
fn in_band_hevc_parameter_sets_make_a_valid_hvc1_stream() {
    let dir = tempfile::tempdir().unwrap();
    let mut packager = CastPackager::new(config(dir.path(), None)).unwrap();
    let sets = rap_nals()[..3].to_vec();
    feed(&mut packager, 0..181, &sets, true, &mut 0);
    assert_hevc_stream(dir.path());
}

#[test]
fn out_of_band_hevc_extradata_as_annex_b_or_hvcc_starts_the_stream() {
    let record = HevcDecoderConfig::from_initial_rap(RAP)
        .unwrap()
        .description;
    for extradata in [annex_b(&rap_nals()[..3]), record] {
        let dir = tempfile::tempdir().unwrap();
        let mut packager = CastPackager::new(config(dir.path(), Some(extradata))).unwrap();
        feed(&mut packager, 0..181, &[], false, &mut 0);
        assert_hevc_stream(dir.path());
    }
}

#[test]
fn changed_hevc_parameter_sets_write_a_new_init_behind_a_discontinuity() {
    let dir = tempfile::tempdir().unwrap();
    let mut packager = CastPackager::new(config(dir.path(), None)).unwrap();
    let mut sets = rap_nals()[..3].to_vec();
    let mut next_audio = 0;
    feed(&mut packager, 0..120, &sets, true, &mut next_audio);
    sets[2].push(0x80); // another PPS
    feed(&mut packager, 120..241, &sets, true, &mut next_audio);
    let report = validate(dir.path());
    assert_eq!(report.discontinuities, 1);
    let playlist = String::from_utf8(read(dir.path(), "video.m3u8")).unwrap();
    assert!(
        playlist.contains("#EXT-X-MAP:URI=\"init-v-7-1.mp4\""),
        "{playlist}"
    );
}

#[test]
fn h264_extradata_is_refused_for_an_hevc_rendition() {
    let dir = tempfile::tempdir().unwrap();
    let h264 = vec![0, 0, 0, 1, 0x67, 0x64, 0, 0x28, 0, 0, 0, 1, 0x68, 0xEB];
    let error = CastPackager::new(config(dir.path(), Some(h264)))
        .unwrap_err()
        .to_string();
    assert!(error.contains("no VPS, SPS and PPS"), "{error}");
}
