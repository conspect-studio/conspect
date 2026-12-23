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
