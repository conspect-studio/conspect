//! The licensing loop's PoP encoding: known not to match the backend and kept on
//! purpose until the engine can install the lease the backend returns
//! (conspect#1104, ADR-I007 amendment). These tests pin today's bytes so the
//! loop's behaviour (a harmless `pop-invalid`) cannot change by accident. They
//! were the integration tests in `tests/heartbeat_pop.rs`,
//! `tests/heartbeat_activate.rs` and `tests/heartbeat_rebind.rs`; they moved here
//! unchanged when the encoder became crate-private.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::doc_markdown,
    clippy::items_after_statements,
    clippy::missing_panics_doc
)]

use base64::Engine as _;
use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};

use super::{
    build_activate_request, build_deactivate_request, build_rebind_request, DeviceChallenge,
    DeviceIdentity, DeviceSigner, PopError,
};
use super::{
    unverified_licensing_pop_activate_header, unverified_licensing_pop_deactivate_header,
    unverified_licensing_pop_header, unverified_licensing_pop_preimage,
    unverified_licensing_pop_rebind_header,
};

/// A fixed, deterministic device signer over a known Ed25519 seed — lets a test
/// build a PoP proof AND verify it against the matching public key. The
/// production `DeviceSigner` is the cli's persisted keypair; this stands in for it.
struct FixedDeviceSigner {
    key: SigningKey,
}

impl FixedDeviceSigner {
    fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            key: SigningKey::from_bytes(&seed),
        }
    }
    fn verifying_key(&self) -> VerifyingKey {
        self.key.verifying_key()
    }
}

impl DeviceSigner for FixedDeviceSigner {
    fn public_key_raw(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }
    fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.key.sign(message).to_bytes()
    }
}

/// A small hand-rolled CBOR reader for asserting the pre-image's exact structure
/// (we re-derive the bytes the encoder MUST produce; this is the byte-exact pin,
/// independent of the encoder under test).
fn cbor_head(major: u8, n: u64) -> Vec<u8> {
    let mt = major << 5;
    if n < 24 {
        vec![mt | (n as u8)]
    } else if let Ok(b) = u8::try_from(n) {
        vec![mt | 0x18, b]
    } else if let Ok(b) = u16::try_from(n) {
        let mut v = vec![mt | 0x19];
        v.extend_from_slice(&b.to_be_bytes());
        v
    } else if let Ok(b) = u32::try_from(n) {
        let mut v = vec![mt | 0x1a];
        v.extend_from_slice(&b.to_be_bytes());
        v
    } else {
        let mut v = vec![mt | 0x1b];
        v.extend_from_slice(&n.to_be_bytes());
        v
    }
}
fn tstr(s: &str) -> Vec<u8> {
    let mut v = cbor_head(3, s.len() as u64);
    v.extend_from_slice(s.as_bytes());
    v
}
fn bstr(b: &[u8]) -> Vec<u8> {
    let mut v = cbor_head(2, b.len() as u64);
    v.extend_from_slice(b);
    v
}
fn uint(n: u64) -> Vec<u8> {
    cbor_head(0, n)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

// A valid 64-char (32-byte) lower-case-hex nonce. NOTE: the spec's own DeviceChallenge
// `example` value is 65 chars — it violates its own `^[0-9a-f]{64}$` pattern (the spec
// examples are illustrative/unreliable, like the `g1gg…` header example). We use a
// genuinely-64-char value so the test exercises the real wire shape.
const NONCE_HEX: &str = "9f3a2b6e1c0e9b41a4c92d7e3b8f10c25e6a7d3f49b0c81e2f5a6d7c8b9e0f1a";

#[test]
fn the_pop_pre_image_is_a_byte_exact_canonical_cbor_map() {
    // The pre-image is a deterministic-CBOR map(6) over the spec's field order:
    // htm | htu | sha256(body) | instance_id | nonce | iat (ADR-I007).
    let htm = "POST";
    let htu = "https://api.conspect.studio/v0/organisations/org_test/heartbeat";
    let body = br#"{"bindingId":"ib_fab_0001"}"#;
    let instance_id = "inst_2b6e1c0e9b41";
    let nonce_raw = hex_to_32(NONCE_HEX);
    let iat: i64 = 1_790_000_000;

    let got =
        unverified_licensing_pop_preimage(htm, htu, body, instance_id, NONCE_HEX, iat).unwrap();

    // Re-derive the exact bytes the encoder MUST emit (map(6), canonical fields).
    let mut want = Vec::new();
    want.extend_from_slice(&cbor_head(5, 6)); // map(6)
    want.extend_from_slice(&tstr("htm"));
    want.extend_from_slice(&tstr(htm));
    want.extend_from_slice(&tstr("htu"));
    want.extend_from_slice(&tstr(htu));
    want.extend_from_slice(&tstr("sha256_body"));
    want.extend_from_slice(&bstr(&sha256(body)));
    want.extend_from_slice(&tstr("instance_id"));
    want.extend_from_slice(&tstr(instance_id));
    want.extend_from_slice(&tstr("nonce"));
    want.extend_from_slice(&bstr(&nonce_raw));
    want.extend_from_slice(&tstr("iat"));
    want.extend_from_slice(&uint(iat as u64));

    assert_eq!(
        got, want,
        "the PoP pre-image must be the byte-exact canonical CBOR the server recomputes"
    );
}

#[test]
fn the_pop_pre_image_carries_the_raw_32_byte_nonce_not_the_hex_text() {
    // The nonce in the pre-image is the 32 RAW bytes decoded from the 64-hex
    // challenge, as a CBOR byte string — never the 64-char hex text.
    let pre = unverified_licensing_pop_preimage(
        "POST",
        "https://h/v0/x",
        b"{}",
        "inst_x",
        NONCE_HEX,
        1_790_000_000,
    )
    .unwrap();
    let raw = hex_to_32(NONCE_HEX);
    // The 32 raw bytes appear; the 64-char hex string does not.
    assert!(
        windows_contains(&pre, &raw),
        "the raw 32-byte nonce must be embedded"
    );
    assert!(
        !windows_contains(&pre, NONCE_HEX.as_bytes()),
        "the hex TEXT of the nonce must NOT be embedded (it is decoded to raw bytes)"
    );
}

#[test]
fn a_non_hex_nonce_is_rejected_not_silently_mis_encoded() {
    // A nonce that is not 64 lower-case hex is a hard error (fail closed) — never a
    // silently truncated/zero-padded pre-image.
    let err =
        unverified_licensing_pop_preimage("POST", "https://h/v0/x", b"{}", "inst_x", "not-hex", 1)
            .err();
    assert!(matches!(err, Some(PopError::Nonce(_))));

    let err_short =
        unverified_licensing_pop_preimage("POST", "https://h/v0/x", b"{}", "inst_x", "abcd", 1)
            .err();
    assert!(matches!(err_short, Some(PopError::Nonce(_))));
}

#[test]
fn the_pop_header_is_a_self_verifiable_cose_sign1_over_the_pre_image() {
    // The header value is base64(COSE_Sign1). Decode it, and verify the COSE
    // signature against the device PUBLIC key over the reconstructed pre-image —
    // exactly the check an independent verifier (the server) performs. This is an
    // honest self-check, NOT live-server validation (ADR-I007 rule-26 follow-up).
    let signer = FixedDeviceSigner::from_seed([42u8; 32]);
    let htm = "POST";
    let htu = "https://api.conspect.studio/v0/organisations/org_test/heartbeat";
    let body = br#"{"bindingId":"ib_fab_0001","nonce":"..."}"#;
    let instance_id = "inst_2b6e1c0e9b41";
    let iat: i64 = 1_790_000_000;

    let header =
        unverified_licensing_pop_header(&signer, htm, htu, body, instance_id, NONCE_HEX, iat)
            .unwrap();

    // The header decodes as STANDARD base64 (RFC 4648 §4).
    let cose_bytes = base64::engine::general_purpose::STANDARD
        .decode(&header)
        .expect("the PoP header must be standard base64");

    // It parses as an (untagged) COSE_Sign1.
    use coset::{CborSerializable as _, CoseSign1};
    let sign1 = CoseSign1::from_slice(&cose_bytes).expect("a valid COSE_Sign1");

    // The expected pre-image (what the server recomputes from the request).
    let expected_pre =
        unverified_licensing_pop_preimage(htm, htu, body, instance_id, NONCE_HEX, iat).unwrap();
    // The COSE payload IS the pre-image (attached).
    assert_eq!(
        sign1.payload.as_deref(),
        Some(expected_pre.as_slice()),
        "the COSE_Sign1 payload must be the canonical pre-image"
    );

    // Verify the signature over the COSE Sig_structure against the device key.
    let vk = signer.verifying_key();
    sign1
        .verify_signature(b"", |sig, tbs| {
            let signature = ed25519_dalek::Signature::from_slice(sig)
                .map_err(|e| format!("bad sig bytes: {e}"))?;
            vk.verify_strict(tbs, &signature)
                .map_err(|e| format!("sig verify failed: {e}"))
        })
        .expect("the produced COSE_Sign1 must verify against the device public key");
}

#[test]
fn the_pop_header_protected_alg_is_eddsa() {
    // The protected header pins alg = EdDSA (-8) so the server selects Ed25519.
    let signer = FixedDeviceSigner::from_seed([7u8; 32]);
    let header = unverified_licensing_pop_header(
        &signer,
        "POST",
        "https://h/v0/x",
        b"{}",
        "inst_x",
        NONCE_HEX,
        1_790_000_000,
    )
    .unwrap();
    let cose_bytes = base64::engine::general_purpose::STANDARD
        .decode(&header)
        .unwrap();
    use coset::iana;
    use coset::{Algorithm, CborSerializable as _, CoseSign1};
    let sign1 = CoseSign1::from_slice(&cose_bytes).unwrap();
    assert_eq!(
        sign1.protected.header.alg,
        Some(Algorithm::Assigned(iana::Algorithm::EdDSA)),
        "the protected header must pin alg = EdDSA (-8)"
    );
}

#[test]
fn a_changed_body_changes_the_proof_no_signature_reuse() {
    // The body hash is bound into the pre-image, so two different bodies produce
    // different proofs — a captured proof cannot be replayed onto a different body.
    let signer = FixedDeviceSigner::from_seed([9u8; 32]);
    let a = unverified_licensing_pop_header(
        &signer,
        "POST",
        "https://h/v0/x",
        br#"{"a":1}"#,
        "inst_x",
        NONCE_HEX,
        1_790_000_000,
    )
    .unwrap();
    let b = unverified_licensing_pop_header(
        &signer,
        "POST",
        "https://h/v0/x",
        br#"{"a":2}"#,
        "inst_x",
        NONCE_HEX,
        1_790_000_000,
    )
    .unwrap();
    assert_ne!(a, b, "a different body must yield a different PoP proof");
}

// --- helpers -------------------------------------------------------------------

fn hex_to_32(s: &str) -> [u8; 32] {
    let bytes = hex::decode(s).expect("valid hex");
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

fn windows_contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn the_activate_pop_proof_binds_the_server_instance_id() {
    // THE correctness keystone: on first contact the PoP pre-image's `instance_id`
    // must be the SERVER-assigned challenge.instanceId — so the proof, the binding,
    // and the lease share one server id. (A proof bound to the device's own
    // instance_id would not match the binding the server reserved → pop-invalid.)
    let signer = FixedDeviceSigner::from_seed([42u8; 32]);
    let htu = "https://api.conspect.studio/v0/organisations/org_test/activate";
    // The activate body bytes the transport will send (the proof binds sha256 of these).
    let challenge = DeviceChallenge::new(
        NONCE_HEX.to_owned(),
        i64::MAX,
        "ib_01931d4e7b2a7c009f3a2b6e1c0e9b41".to_owned(),
    );
    let req = build_activate_request(
        &enrolling_identity(),
        signer.public_key_raw(),
        &challenge,
        None,
    );
    let body = serde_json::to_vec(&req).expect("serialize");
    let iat: i64 = 1_790_000_000;

    // The header is base64(COSE_Sign1) over the canonical pre-image, with the
    // server-assigned instance id bound in.
    let header = unverified_licensing_pop_activate_header(
        &signer,
        htu,
        &body,
        "ib_01931d4e7b2a7c009f3a2b6e1c0e9b41",
        NONCE_HEX,
        iat,
    )
    .unwrap();
    let cose_bytes = base64::engine::general_purpose::STANDARD
        .decode(&header)
        .expect("standard base64");
    use coset::{CborSerializable as _, CoseSign1};
    let sign1 = CoseSign1::from_slice(&cose_bytes).expect("valid COSE_Sign1");

    // The payload IS the canonical pre-image bound to the SERVER instance id.
    let expected_server = unverified_licensing_pop_preimage(
        "POST",
        htu,
        &body,
        "ib_01931d4e7b2a7c009f3a2b6e1c0e9b41",
        NONCE_HEX,
        iat,
    )
    .unwrap();
    assert_eq!(
        sign1.payload.as_deref(),
        Some(expected_server.as_slice()),
        "the activate proof must bind the SERVER-assigned instance_id"
    );
    // And NOT the device's own instance id.
    let with_device_id =
        unverified_licensing_pop_preimage("POST", htu, &body, "inst_2b6e1c0e9b41", NONCE_HEX, iat)
            .unwrap();
    assert_ne!(
        sign1.payload.as_deref(),
        Some(with_device_id.as_slice()),
        "the activate proof must NOT bind the device's own instance_id"
    );

    // The produced COSE_Sign1 verifies against the device PUBLIC key (self-check).
    let vk = signer.verifying_key();
    sign1
        .verify_signature(b"", |sig, tbs| {
            let signature = ed25519_dalek::Signature::from_slice(sig)
                .map_err(|e| format!("bad sig bytes: {e}"))?;
            vk.verify_strict(tbs, &signature)
                .map_err(|e| format!("verify failed: {e}"))
        })
        .expect("the activate COSE_Sign1 must verify against the device public key");
}

#[test]
fn the_rebind_pop_proof_binds_the_devices_own_instance_id() {
    // THE correctness keystone for rebind: the PoP pre-image's `instance_id` must be
    // the device's OWN durable id (continuity) — NOT the challenge's server-assigned
    // id (which is for first-contact activate). A proof bound to the wrong id is
    // pop-invalid against the existing binding.
    let signer = FixedDeviceSigner::from_seed([42u8; 32]);
    let htu = "https://api.conspect.studio/v0/organisations/org_test/rebind";
    let req = build_rebind_request(&bound_identity(), LICENCE_ID, &challenge());
    let body = serde_json::to_vec(&req).expect("serialize");
    let iat: i64 = 1_790_000_000;

    let header =
        unverified_licensing_pop_rebind_header(&signer, htu, &body, "inst_prod_a", NONCE_HEX, iat)
            .expect("rebind pop header");
    let cose_bytes = base64::engine::general_purpose::STANDARD
        .decode(&header)
        .expect("standard base64");
    use coset::{CborSerializable as _, CoseSign1};
    let sign1 = CoseSign1::from_slice(&cose_bytes).expect("valid COSE_Sign1");

    let expected_own =
        unverified_licensing_pop_preimage("POST", htu, &body, "inst_prod_a", NONCE_HEX, iat)
            .unwrap();
    assert_eq!(
        sign1.payload.as_deref(),
        Some(expected_own.as_slice()),
        "the rebind proof must bind the device's OWN instance_id"
    );
    let with_challenge_id = unverified_licensing_pop_preimage(
        "POST",
        htu,
        &body,
        "ib_server_assigned_should_be_ignored",
        NONCE_HEX,
        iat,
    )
    .unwrap();
    assert_ne!(
        sign1.payload.as_deref(),
        Some(with_challenge_id.as_slice()),
        "the rebind proof must NOT bind the server-assigned challenge instanceId"
    );

    // The produced COSE_Sign1 verifies against the device PUBLIC key (self-check).
    let vk = signer.verifying_key();
    sign1
        .verify_signature(b"", |sig, tbs| {
            let signature = ed25519_dalek::Signature::from_slice(sig)
                .map_err(|e| format!("bad sig bytes: {e}"))?;
            vk.verify_strict(tbs, &signature)
                .map_err(|e| format!("verify failed: {e}"))
        })
        .expect("the rebind COSE_Sign1 must verify against the device public key");
}

#[test]
fn the_deactivate_pop_proof_binds_the_devices_own_instance_id_and_verifies() {
    let signer = FixedDeviceSigner::from_seed([7u8; 32]);
    let htu = "https://api.conspect.studio/v0/organisations/org_test/deactivate";
    let req = build_deactivate_request("ib_01931d4e7b2a7c009f3a2b6e1c0e9b41", NONCE_HEX);
    let body = serde_json::to_vec(&req).expect("serialize");
    let iat: i64 = 1_790_000_000;

    let header = unverified_licensing_pop_deactivate_header(
        &signer,
        htu,
        &body,
        "inst_prod_a",
        NONCE_HEX,
        iat,
    )
    .expect("deactivate pop header");
    let cose_bytes = base64::engine::general_purpose::STANDARD
        .decode(&header)
        .expect("standard base64");
    use coset::{CborSerializable as _, CoseSign1};
    let sign1 = CoseSign1::from_slice(&cose_bytes).expect("valid COSE_Sign1");

    let expected_own =
        unverified_licensing_pop_preimage("POST", htu, &body, "inst_prod_a", NONCE_HEX, iat)
            .unwrap();
    assert_eq!(
        sign1.payload.as_deref(),
        Some(expected_own.as_slice()),
        "the deactivate proof must bind the device's OWN instance_id"
    );

    let vk = signer.verifying_key();
    sign1
        .verify_signature(b"", |sig, tbs| {
            let signature = ed25519_dalek::Signature::from_slice(sig)
                .map_err(|e| format!("bad sig bytes: {e}"))?;
            vk.verify_strict(tbs, &signature)
                .map_err(|e| format!("verify failed: {e}"))
        })
        .expect("the deactivate COSE_Sign1 must verify against the device public key");
}

const LICENCE_ID: &str = "lic_8d3b2a1f04c9e750";

fn enrolling_identity() -> DeviceIdentity {
    DeviceIdentity {
        machine_id: "mch_7c2a1f04c9e75031".to_owned(),
        instance_id: "inst_2b6e1c0e9b41".to_owned(),
        binding_id: None,
        fingerprint_digest: "1".repeat(64),
        fingerprint_score: 95,
        hardware_digest: "hwd_2b6e1c0e9b41".to_owned(),
        instance_discriminator_hash: "disc_9f3a2b6e1c0e".to_owned(),
        instance_discriminator_digest: "2".repeat(64),
        app_version: "0.1.0-test".to_owned(),
        device_public_key_b64url: String::new(),
    }
}

fn bound_identity() -> DeviceIdentity {
    DeviceIdentity {
        machine_id: "mch_7c2a1f04c9e75031".to_owned(),
        instance_id: "inst_prod_a".to_owned(),
        binding_id: Some("ib_01931d4e7b2a7c009f3a2b6e1c0e9b41".to_owned()),
        fingerprint_digest: "a".repeat(64),
        fingerprint_score: 95,
        hardware_digest: "hwd_2b6e1c0e9b41".to_owned(),
        instance_discriminator_hash: "disc_9f3a2b6e1c0e".to_owned(),
        instance_discriminator_digest: "2".repeat(64),
        app_version: "0.1.0-test".to_owned(),
        device_public_key_b64url: String::new(),
    }
}

fn challenge() -> DeviceChallenge {
    DeviceChallenge::new(
        NONCE_HEX.to_owned(),
        i64::MAX,
        "ib_server_assigned_should_be_ignored".to_owned(),
    )
}

/// conspect#1104: today's exact licensing header bytes (Ed25519 is deterministic),
/// so the loop's wire cannot change until the lease fix switches it deliberately.
#[test]
fn todays_licensing_header_bytes_are_pinned() {
    let signer = FixedDeviceSigner::from_seed([42u8; 32]);
    let header = unverified_licensing_pop_header(
        &signer,
        "POST",
        "https://api.conspect.studio/v0/organisations/org_test/heartbeat",
        br#"{"bindingId":"ib_fab_0001"}"#,
        "inst_2b6e1c0e9b41",
        NONCE_HEX,
        1_790_000_000,
    )
    .unwrap();
    use sha2::{Digest as _, Sha256};
    let digest: String =
        Sha256::digest(header.as_bytes())
            .iter()
            .fold(String::new(), |mut s, b| {
                use std::fmt::Write as _;
                let _ = write!(s, "{b:02x}");
                s
            });
    assert_eq!(
        digest,
        "6185319df387c8e29738f67f89c143131c416eb48b902567f1b1bf0c88016b75"
    );
}
