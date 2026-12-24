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
        SourceKind::Moq { token, audio } => {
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
        SourceKind::Moq { token, audio } => {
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
