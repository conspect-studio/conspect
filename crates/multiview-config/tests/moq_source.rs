//! `SourceKind::Moq`: the Media-over-QUIC contribution source
//! (`docs/architecture/moq-ingest.md`). Its ingest URL is derived from the
//! source id and leased per publish (`POST /api/v1/sources/{id}/moq-publish`),
//! never configured. `token = None` means a lease needs a Write-scope API key
//! or an account engine session. Pure serde + validation.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use multiview_config::{Source, SourceKind};

#[test]
fn moq_source_minimal_defaults() {
    let src: Source = toml::from_str("id = \"phone-1\"\nkind = \"moq\"\n").expect("parse");
    match &src.kind {
        SourceKind::Moq { token, audio, .. } => {
            assert_eq!(*token, None, "token defaults to None (key or session only)");
            assert!(*audio, "audio defaults to true (camera + mic granted)");
        }
        other => panic!("expected Moq, got {other:?}"),
    }
    src.validate().expect("minimal moq source validates");
    assert!(
        !src.kind.is_synthetic(),
        "a MoQ contribution is decoded media"
    );
}

#[test]
fn moq_source_full_roundtrip_toml_and_json() {
    let original: Source =
        toml::from_str("id = \"phone-1\"\nkind = \"moq\"\ntoken = \"s3cret\"\naudio = false\n")
            .expect("parse");
    let reparsed: Source =
        toml::from_str(&toml::to_string(&original).expect("serialize")).expect("re-parse");
    assert_eq!(original, reparsed, "TOML round-trip identity");
    match &original.kind {
        SourceKind::Moq { token, audio, .. } => {
            assert_eq!(token.as_deref(), Some("s3cret"));
            assert!(!audio);
        }
        other => panic!("expected Moq, got {other:?}"),
    }
    original.validate().expect("full moq source validates");

    let minimal: Source =
        serde_json::from_str(r#"{ "id": "phone-1", "kind": "moq" }"#).expect("json");
    let json = serde_json::to_string(&minimal).expect("serialize json");
    assert!(json.contains("\"kind\":\"moq\""), "{json}");
    assert!(
        !json.contains("token") && !json.contains("audio"),
        "defaults skipped: {json}"
    );
}

#[test]
fn moq_source_empty_token_rejected() {
    let src: Source =
        toml::from_str("id = \"phone-1\"\nkind = \"moq\"\ntoken = \"\"\n").expect("parses");
    let err = src
        .validate()
        .expect_err("an empty token is a misconfiguration");
    assert!(err.to_string().contains("token"), "names the token: {err}");
}

#[test]
fn moq_source_has_no_url_field() {
    // The ingest URL is derived, never authored: an unknown `url` is refused
    // rather than silently ignored only if the schema denies unknown fields;
    // either way it must not become the ingest target.
    let parsed: Result<Source, _> =
        toml::from_str("id = \"phone-1\"\nkind = \"moq\"\nurl = \"https://evil\"\n");
    if let Ok(src) = parsed {
        assert!(matches!(src.kind, SourceKind::Moq { .. }));
        assert!(
            !toml::to_string(&src).unwrap().contains("evil"),
            "url never retained"
        );
    }
}

/// A phone over `MoQ` is played 250 ms behind real time by default: that
/// rides out a 250 ms network dropout without a gap, at the cost of 250 ms
/// on that contributor's sound and picture. 40 ms to 1 s may be set; the
/// lead is policy (a live edit never restarts the decode).
#[test]
fn moq_lead_defaults_to_250_ms_and_is_bounded_policy() {
    let src: Source = toml::from_str("id = \"phone-1\"\nkind = \"moq\"\n").expect("parse");
    assert_eq!(src.kind.moq_lead_ms(), Some(250));
    let json = serde_json::to_string(&src).expect("json");
    assert!(!json.contains("lead_ms"), "the default is skipped: {json}");

    let short: Source =
        toml::from_str("id = \"phone-1\"\nkind = \"moq\"\nlead_ms = 40\n").expect("parse");
    short.validate().expect("40 ms is allowed");
    assert_eq!(short.kind.moq_lead_ms(), Some(40));
    for bad in [39u32, 1001] {
        let src: Source = toml::from_str(&format!(
            "id = \"phone-1\"\nkind = \"moq\"\nlead_ms = {bad}\n"
        ))
        .expect("parse");
        let err = src.validate().expect_err("out of range").to_string();
        assert!(err.contains("lead_ms"), "{err}");
    }
    // Only the lead differs: the same media (the producer keeps running).
    let long: Source =
        toml::from_str("id = \"phone-1\"\nkind = \"moq\"\nlead_ms = 500\n").expect("parse");
    assert!(src_same(&short, &long));
    let other: Source = toml::from_str("id = \"cam\"\nkind = \"bars\"\n").expect("parse");
    assert_eq!(other.kind.moq_lead_ms(), None);
}

fn src_same(a: &Source, b: &Source) -> bool {
    a.same_media(b)
}
