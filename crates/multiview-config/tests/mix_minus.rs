//! Mix-minus returns (#1070): `[outputs.audio] exclude = [...]` parses,
//! round-trips, keeps existing documents unchanged and rejects bad references.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fmt::Write as _;

use multiview_config::{ConfigError, MultiviewConfig, OutputAudioMode};

const HEAD: &str = r##"
schema_version = 1
[canvas]
width = 64
height = 64
fps = "25/1"
pixel_format = "nv12"
background = "#101014"
[canvas.color]
profile = "sdr-bt709-limited"
[layout]
kind = "grid"
columns = ["1fr"]
rows = ["1fr"]
areas = ["a"]
[[sources]]
id = "phone_a"
kind = "test"
[[sources]]
id = "phone_b"
kind = "test"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "phone_a"
"##;

fn output(id: &str, audio: &str) -> String {
    format!(
        r#"
[[outputs]]
id = "{id}"
kind = "hls"
path = "/tmp/mix-minus-config/{id}/index.m3u8"
codec = "mpeg2video"
segment_ms = 1000
{audio}
"#
    )
}

fn doc(outputs: &[String]) -> String {
    let mut text = HEAD.to_owned();
    for o in outputs {
        text.push_str(o);
    }
    text
}

fn invalid(text: &str, needle: &str) {
    let cfg = MultiviewConfig::load_from_toml(text).expect("parses");
    let err = cfg.validate().expect_err("must be rejected");
    assert!(matches!(err, ConfigError::Validation(_)), "got {err:?}");
    assert!(err.to_string().contains(needle), "{needle:?} in {err}");
}

#[test]
fn exclude_parses_validates_and_round_trips() {
    let text = doc(&[
        output(
            "return_a",
            "[outputs.audio]\nmode = \"program\"\nexclude = [\"phone_a\"]",
        ),
        output(
            "return_b",
            "[outputs.audio]\nmode = \"program\"\nexclude = [\"phone_b\"]",
        ),
    ]);
    let cfg = MultiviewConfig::load_from_toml(&text).unwrap();
    cfg.validate().unwrap();
    let audio = cfg.outputs[0].audio().unwrap();
    assert_eq!(audio.mode, OutputAudioMode::Program);
    assert_eq!(audio.exclude, vec!["phone_a".to_owned()]);
    assert_eq!(audio.exclusion_set(), Some(vec!["phone_a".to_owned()]));
    let again = MultiviewConfig::load_from_toml(&cfg.to_toml().unwrap()).unwrap();
    assert_eq!(cfg, again);
    let json = MultiviewConfig::load_from_json(&cfg.to_json().unwrap()).unwrap();
    assert_eq!(cfg, json);
}

#[test]
fn an_existing_selection_has_no_exclusion_and_serialises_without_the_field() {
    let text = doc(&[output("plain", "[outputs.audio]\nmode = \"program\"")]);
    let cfg = MultiviewConfig::load_from_toml(&text).unwrap();
    cfg.validate().unwrap();
    let audio = cfg.outputs[0].audio().unwrap();
    assert_eq!(audio.exclude.len(), 0);
    assert_eq!(audio.exclusion_set(), None);
    assert!(!cfg.to_toml().unwrap().contains("exclude"));
}

#[test]
fn exclusion_sets_are_order_insensitive() {
    let text = doc(&[output(
        "both",
        "[outputs.audio]\nmode = \"auto\"\nexclude = [\"phone_b\", \"phone_a\"]",
    )]);
    let cfg = MultiviewConfig::load_from_toml(&text).unwrap();
    cfg.validate().unwrap();
    assert_eq!(
        cfg.outputs[0].audio().unwrap().exclusion_set(),
        Some(vec!["phone_a".to_owned(), "phone_b".to_owned()])
    );
}

#[test]
fn rejects_an_unknown_source() {
    invalid(
        &doc(&[output(
            "r",
            "[outputs.audio]\nmode = \"program\"\nexclude = [\"ghost\"]",
        )]),
        "unknown source \"ghost\"",
    );
}

#[test]
fn rejects_a_repeated_source() {
    invalid(
        &doc(&[output(
            "r",
            "[outputs.audio]\nmode = \"program\"\nexclude = [\"phone_a\", \"phone_a\"]",
        )]),
        "more than once",
    );
}

#[test]
fn rejects_a_selection_without_the_program_bus() {
    let mut text = doc(&[output(
        "r",
        "[outputs.audio]\nmode = \"tracks\"\ntracks = [\"trk_a\"]\nexclude = [\"phone_a\"]",
    )]);
    text.push_str(
        "[audio]\nsample_rate_hz = 48000\n[[audio.routes]]\ninput_id = \"phone_a\"\n\
         channels = { kind = \"stereo\" }\ntarget_track = \"trk_a\"\n",
    );
    invalid(&text, "needs the program bus");
}

#[test]
fn rejects_combination_with_audio_slots() {
    invalid(
        &doc(&[output(
            "r",
            "[outputs.audio]\nmode = \"program\"\nexclude = [\"phone_a\"]\n\
             [[outputs.slots.audio]]\nbitrate_kbps = 96",
        )]),
        "declares both an `audio` selection and `slots.audio`",
    );
}

#[test]
fn rejects_more_than_the_bounded_number_of_returns() {
    let mut text = HEAD.to_owned();
    for i in 0..9 {
        writeln!(text, "[[sources]]\nid = \"s{i}\"\nkind = \"test\"").unwrap();
    }
    let outputs: Vec<String> = (0..9)
        .map(|i| {
            output(
                &format!("r{i}"),
                &format!("[outputs.audio]\nmode = \"program\"\nexclude = [\"s{i}\"]"),
            )
        })
        .collect();
    for o in &outputs {
        text.push_str(o);
    }
    invalid(&text, "distinct audio `exclude` sets");
}

#[test]
fn rejects_an_unknown_field_still() {
    let text = doc(&[output(
        "r",
        "[outputs.audio]\nmode = \"program\"\nexclude_sources = [\"phone_a\"]",
    )]);
    assert!(MultiviewConfig::load_from_toml(&text).is_err());
}

/// Review F3 (#1070): one `[audio]` block with a discrete track per phone.
fn with_tracks(mut text: String) -> String {
    text.push_str(
        "[audio]\nsample_rate_hz = 48000\n\
         [[audio.routes]]\ninput_id = \"phone_a\"\nchannels = { kind = \"stereo\" }\ntarget_track = \"trk_a\"\n\
         [[audio.routes]]\ninput_id = \"phone_b\"\nchannels = { kind = \"stereo\" }\ntarget_track = \"trk_b\"\n",
    );
    text
}

/// A return never carries the excluded source by its discrete track: an
/// explicit selection of that track is refused.
#[test]
fn rejects_an_explicit_track_fed_by_an_excluded_source() {
    invalid(
        &with_tracks(doc(&[output(
            "r",
            "[outputs.audio]\nmode = \"tracks\"\ntracks = [\"prog\", \"trk_a\"]\nexclude = [\"phone_a\"]",
        )])),
        "track \"trk_a\" carries excluded source \"phone_a\"",
    );
    // Another contributor's track stays selectable.
    let text = with_tracks(doc(&[output(
        "r",
        "[outputs.audio]\nmode = \"tracks\"\ntracks = [\"prog\", \"trk_b\"]\nexclude = [\"phone_a\"]",
    )]));
    let config = MultiviewConfig::load_from_toml(&text).unwrap();
    config.validate().unwrap();
}

/// `auto` resolves every declared track except one fed by an excluded
/// source, on every path that asks what the output carries.
#[test]
fn auto_omits_a_track_fed_by_an_excluded_source() {
    let text = with_tracks(doc(&[output(
        "r",
        "[outputs.audio]\nmode = \"auto\"\nexclude = [\"phone_a\"]",
    )]));
    let config = MultiviewConfig::load_from_toml(&text).unwrap();
    config.validate().unwrap();
    let output = &config.outputs[0];
    assert_eq!(config.excluded_tracks(output), vec!["trk_a"]);
    let (program, tracks) = config.carried_audio(output, &["trk_a", "trk_b"]);
    assert!(program);
    assert_eq!(tracks, vec!["trk_b"]);
}

/// Two `media_player` sources bound to one player are one strip on the
/// bus: excluding either excludes a track routed from the other.
#[test]
fn an_alias_of_the_same_player_excludes_its_track() {
    let players = "[[media_players]]\nid = \"vt\"\n\
                   [[sources]]\nid = \"vt_a\"\nkind = \"media_player\"\nplayer = \"vt\"\n\
                   [[sources]]\nid = \"vt_b\"\nkind = \"media_player\"\nplayer = \"vt\"\n";
    for (excluded, routed) in [("vt_a", "vt_b"), ("vt_b", "vt_a"), ("vt_a", "vt_a")] {
        let mut text = doc(&[output(
            "r",
            &format!(
                "[outputs.audio]\nmode = \"tracks\"\ntracks = [\"prog\", \"trk_vt\"]\nexclude = [\"{excluded}\"]"
            ),
        )]);
        text.push_str(players);
        write!(
            text,
            "[audio]\nsample_rate_hz = 48000\n[[audio.routes]]\ninput_id = \"{routed}\"\n\
             channels = {{ kind = \"stereo\" }}\ntarget_track = \"trk_vt\"\n"
        )
        .unwrap();
        invalid(&text, "carries excluded source");
    }
}

/// `slots.audio` cannot bypass the rule: it cannot carry `exclude` at all.
#[test]
fn slots_audio_cannot_reach_an_excluded_track() {
    invalid(
        &with_tracks(doc(&[output(
            "r",
            "[outputs.audio]\nmode = \"program\"\nexclude = [\"phone_a\"]\n\
             [[outputs.slots.audio]]\n[[outputs.slots.audio]]\ntrack = \"trk_a\"",
        )])),
        "declares both an `audio` selection and `slots.audio`",
    );
}

/// Review F5 (#1070): NDI, AES67 and a display head take the programme PCM
/// directly, so `exclude` there would deliver the excluded source: refused.
#[test]
fn rejects_exclude_on_an_output_that_cannot_carry_a_return() {
    let audio = "[outputs.audio]\nmode = \"program\"\nexclude = [\"phone_a\"]";
    for (kind, fields) in [
        ("aes67", "label = \"a\"\nmulticast = \"[ff3e::1]:5004\""),
        ("ndi", "name = \"Return\""),
        ("display", "connector = \"HDMI-A-1\""),
    ] {
        let mut text = doc(&[]);
        write!(
            text,
            "[[outputs]]\nid = \"r\"\nkind = \"{kind}\"\n{fields}\n{audio}\n"
        )
        .unwrap();
        invalid(&text, "cannot carry a mix-minus return");
    }
    // The muxed kinds still accept it.
    let config = MultiviewConfig::load_from_toml(&doc(&[output("r", audio)])).unwrap();
    config.validate().unwrap();
}

/// Follow-up 2: a WebRTC output carries its return as Opus on its WHEP / WHIP
/// session, so `exclude` is accepted there.
#[test]
fn a_webrtc_or_whip_push_output_carries_a_return() {
    let audio = "[outputs.audio]\nmode = \"program\"\nexclude = [\"phone_a\"]";
    for (kind, fields) in [
        ("webrtc", "label = \"w\"\ncodec = \"h264\""),
        (
            "whip_push",
            "url = \"https://example.invalid/whip\"\ncodec = \"h264\"",
        ),
    ] {
        let mut text = doc(&[]);
        write!(
            text,
            "[[outputs]]\nid = \"r\"\nkind = \"{kind}\"\n{fields}\n{audio}\n"
        )
        .unwrap();
        let config = MultiviewConfig::load_from_toml(&text).unwrap();
        config.validate().unwrap();
    }
}
