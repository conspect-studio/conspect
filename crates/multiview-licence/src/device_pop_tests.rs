//! The device-PoP wire against the Worker's golden vectors (ADR-0042).
//!
//! The backend is the reference. `device_pop_golden_vectors.json`
//! is a byte copy of conspect-studio/web
//! `apps/signer/test/fixtures/device-pop-golden-vectors.json` (copied at web main
//! aded5770, last changed there in 217a0ab2; SHA-256 pinned below so a local edit cannot drift silently;
//! re-copy and re-pin when the web file changes, never edit it here): the
//! pre-image and the `Sig_structure` the server recomputes. The envelope test pins the server's decoder: an untagged
//! 4-element `COSE_Sign1` with the protected `{1:-8}`, the unprotected
//! `{256: iat}`, a nil (detached) payload and a 64-byte signature.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::items_after_statements,
    clippy::doc_markdown
)]

use ed25519_dalek::{Signer as _, SigningKey, Verifier as _};
use sha2::{Digest as _, Sha256};

use super::testing::{verify_pop_header, PopRequest};
use super::{
    canonical_pop_preimage, canonical_pop_preimage_from_hash, device_link_pop_header,
    pop_header_value, pop_htu, pop_sig_structure, DeviceLinkTarget,
};
use crate::heartbeat::{DeviceSigner, PopError};

/// SHA-256 of the copied fixture (see the module note).
const FIXTURE_SHA256: &str = "57e2a87b3fd0baa0b11de5473ae42da0675c78a345850871b7b4515d684d5910";

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn the_pre_image_and_sig_structure_match_the_worker_golden_vectors() {
    let raw = include_str!("device_pop_golden_vectors.json");
    assert_eq!(
        hex_lower(&Sha256::digest(raw.as_bytes())),
        FIXTURE_SHA256,
        "the golden vectors must stay a byte copy of the web repo's file"
    );
    let vectors: serde_json::Value = serde_json::from_str(raw).unwrap();
    let vectors = vectors.as_array().unwrap();
    assert!(vectors.len() >= 2);
    for v in vectors {
        let b = &v["binding"];
        let body_hash: [u8; 32] = hex(b["bodySha256"].as_str().unwrap()).try_into().unwrap();
        let pre = canonical_pop_preimage_from_hash(
            b["htm"].as_str().unwrap(),
            b["htu"].as_str().unwrap(),
            &body_hash,
            b["instanceId"].as_str().unwrap(),
            b["nonce"].as_str().unwrap(),
            b["iat"].as_i64().unwrap(),
        )
        .unwrap();
        assert_eq!(
            pre,
            hex(v["preImageHex"].as_str().unwrap()),
            "{}",
            v["name"]
        );
        assert_eq!(
            pop_sig_structure(&pre),
            hex(v["sigStructureHex"].as_str().unwrap()),
            "{}",
            v["name"]
        );
    }
}

fn hex_lower(b: &[u8]) -> String {
    use std::fmt::Write as _;
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

struct Fixed(SigningKey);

impl DeviceSigner for Fixed {
    fn public_key_raw(&self) -> [u8; 32] {
        self.0.verifying_key().to_bytes()
    }
    fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.0.sign(message).to_bytes()
    }
}

#[test]
fn the_header_is_the_detached_envelope_the_worker_decodes() {
    use base64::Engine as _;
    let signer = Fixed(SigningKey::from_bytes(&[9; 32]));
    let nonce = "ab".repeat(32);
    let iat = 1_750_000_000_i64;
    let header = pop_header_value(
        &signer,
        "GET",
        "https://x/v0/a?b=c",
        b"",
        "bnd_1",
        &nonce,
        iat,
    )
    .unwrap();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(header)
        .unwrap();
    // array(4), bstr(3) {1:-8}, map(1) {256: iat (uint32)}, nil, bstr(64)
    let mut expected = vec![0x84, 0x43, 0xa1, 0x01, 0x27, 0xa1, 0x19, 0x01, 0x00, 0x1a];
    expected.extend_from_slice(&u32::try_from(iat).unwrap().to_be_bytes());
    expected.extend_from_slice(&[0xf6, 0x58, 0x40]);
    assert_eq!(&bytes[..expected.len()], expected.as_slice());
    assert_eq!(bytes.len(), expected.len() + 64);
    // The signature verifies over the Sig_structure of the recomputed pre-image.
    let pre =
        canonical_pop_preimage("GET", "https://x/v0/a?b=c", b"", "bnd_1", &nonce, iat).unwrap();
    let sig = ed25519_dalek::Signature::from_slice(&bytes[expected.len()..]).unwrap();
    signer
        .0
        .verifying_key()
        .verify(&pop_sig_structure(&pre), &sig)
        .unwrap();
}

const NONCE: &str = "4444444444444444444444444444444444444444444444444444444444444444";
const IAT: i64 = 1_750_000_000;

fn signer() -> Fixed {
    Fixed(SigningKey::from_bytes(&[5; 32]))
}

fn req<'a>(htu: &'a str, body: &'a [u8]) -> PopRequest<'a> {
    PopRequest {
        htm: "POST",
        htu,
        body,
        instance_id: "bnd_1",
        nonce_hex: NONCE,
    }
}

fn proof(htu: &str, body: &[u8]) -> String {
    pop_header_value(&signer(), "POST", htu, body, "bnd_1", NONCE, IAT).unwrap()
}

/// The server binds `c.req.url`: the full URL with scheme, host, port and the
/// query; a different scheme, host, port, path or query is a different request.
#[test]
fn htu_binds_scheme_host_port_path_and_query() {
    let pk = signer().public_key_raw();
    let url = "https://api.example/v0/devices/mch_1/link?orgId=org_1&nonce=ab";
    let p = proof(url, b"");
    assert_eq!(verify_pop_header(&pk, &p, &req(url, b"")), Some(IAT));
    for other in [
        "http://api.example/v0/devices/mch_1/link?orgId=org_1&nonce=ab",
        "https://api2.example/v0/devices/mch_1/link?orgId=org_1&nonce=ab",
        "https://api.example:8443/v0/devices/mch_1/link?orgId=org_1&nonce=ab",
        "https://api.example/v0/devices/mch_2/link?orgId=org_1&nonce=ab",
        "https://api.example/v0/devices/mch_1/link?orgId=org_2&nonce=ab",
        "https://api.example/v0/devices/mch_1/link",
    ] {
        assert_eq!(
            verify_pop_header(&pk, &p, &req(other, b"")),
            None,
            "{other}"
        );
    }
}

/// The engine signs the WHATWG serialisation the Worker reads: lower-case host,
/// no default port, `/` for an empty path, no fragment; the query is kept.
#[test]
fn htu_is_the_whatwg_serialisation_the_worker_reads() {
    assert_eq!(pop_htu("HTTPS://API.Example:443"), "https://api.example/");
    assert_eq!(
        pop_htu("https://api.example/v0/x?a=1#frag"),
        "https://api.example/v0/x?a=1"
    );
    assert_eq!(
        pop_htu("http://[::1]:8787/v0/x?b=2"),
        "http://[::1]:8787/v0/x?b=2"
    );
    assert_eq!(
        pop_htu("conspect:device-reauth:mch_1"),
        "conspect:device-reauth:mch_1"
    );
    // A proof made over the unnormalised form verifies against what the server sees.
    let pk = signer().public_key_raw();
    let p = proof("HTTPS://API.Example:443/v0/x", b"{}");
    assert_eq!(
        verify_pop_header(&pk, &p, &req("https://api.example/v0/x", b"{}")),
        Some(IAT)
    );
}

/// The body, nonce, instance id, method and key are all bound.
#[test]
fn body_nonce_instance_method_and_key_are_bound() {
    let pk = signer().public_key_raw();
    let url = "https://api.example/v0/organisations/org_1/heartbeat";
    let p = proof(url, b"{\"a\":1}");
    assert!(verify_pop_header(&pk, &p, &req(url, b"{\"a\":1}")).is_some());
    assert!(verify_pop_header(&pk, &p, &req(url, b"{\"a\":2}")).is_none());
    let mut r = req(url, b"{\"a\":1}");
    r.nonce_hex = "5555555555555555555555555555555555555555555555555555555555555555";
    assert!(verify_pop_header(&pk, &p, &r).is_none());
    let mut r = req(url, b"{\"a\":1}");
    r.instance_id = "bnd_2";
    assert!(verify_pop_header(&pk, &p, &r).is_none());
    let mut r = req(url, b"{\"a\":1}");
    r.htm = "GET";
    assert!(verify_pop_header(&pk, &p, &r).is_none());
    let other = Fixed(SigningKey::from_bytes(&[6; 32])).public_key_raw();
    assert!(verify_pop_header(&other, &p, &req(url, b"{\"a\":1}")).is_none());
}

/// The server's nonce rule (`^[0-9a-f]{64}$`): the encoder refuses anything else
/// rather than sign a proof the server can only reject.
#[test]
fn the_nonce_must_be_64_lower_case_hex() {
    for bad in ["", "ab", &"A".repeat(64), &"g".repeat(64), &"a".repeat(65)] {
        assert!(
            pop_header_value(&signer(), "GET", "https://x/", b"", "bnd_1", bad, IAT).is_err(),
            "{bad}"
        );
    }
}

/// The server reads `iat` from the unprotected header and checks it within ±60 s
/// of its clock; the engine stamps the proof with its own clock (seconds), and the
/// `iat` is signed (a changed `iat` breaks the signature).
#[test]
fn iat_is_carried_unprotected_and_signed() {
    use base64::Engine as _;
    let pk = signer().public_key_raw();
    let url = "https://api.example/v0/x";
    let p = proof(url, b"");
    let mut bytes = base64::engine::general_purpose::STANDARD
        .decode(&p)
        .unwrap();
    // {256: iat} sits at bytes 5..14; bump the low byte of the uint32.
    assert_eq!(&bytes[5..10], &[0xa1, 0x19, 0x01, 0x00, 0x1a]);
    bytes[13] ^= 1;
    let tampered = base64::engine::general_purpose::STANDARD.encode(&bytes);
    assert!(verify_pop_header(&pk, &tampered, &req(url, b"")).is_none());
    // Small and large iat values use shortest-form CBOR, as the Worker's encoder.
    for iat in [0_i64, 23, 24, 255, 65_535, 4_102_444_800] {
        let p = pop_header_value(&signer(), "POST", url, b"", "bnd_1", NONCE, iat).unwrap();
        assert_eq!(verify_pop_header(&pk, &p, &req(url, b"")), Some(iat));
    }
}

/// The header is STANDARD base64 with padding (the Worker decodes with `atob`),
/// never base64url.
#[test]
fn the_header_is_standard_padded_base64() {
    let p = proof("https://api.example/v0/x", b"");
    assert!(p.len() % 4 == 0, "padded");
    assert!(!p.contains('-') && !p.contains('_'), "not base64url: {p}");
    use base64::Engine as _;
    assert!(base64::engine::general_purpose::STANDARD.decode(&p).is_ok());
}

/// The envelope is an untagged COSE_Sign1 with a detached (nil) payload, decoded
/// independently with `coset`.
#[test]
fn an_independent_cose_decoder_sees_a_detached_sign1() {
    use base64::Engine as _;
    use coset::{iana, Algorithm, CborSerializable as _, CoseSign1, Label};
    let p = proof("https://api.example/v0/x", b"");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&p)
        .unwrap();
    let sign1 = CoseSign1::from_slice(&bytes).unwrap();
    assert_eq!(
        sign1.protected.header.alg,
        Some(Algorithm::Assigned(iana::Algorithm::EdDSA))
    );
    assert_eq!(sign1.payload, None, "detached payload");
    assert_eq!(sign1.signature.len(), 64);
    let rest = &sign1.unprotected.rest;
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].0, Label::Int(256));
    // Verify the signature over the detached payload's Sig_structure with coset.
    let pre = canonical_pop_preimage("POST", "https://api.example/v0/x", b"", "bnd_1", NONCE, IAT)
        .unwrap();
    let vk = signer().0.verifying_key();
    sign1
        .verify_detached_signature(&pre, b"", |sig, tbs| {
            let s = ed25519_dalek::Signature::from_slice(sig).map_err(|e| e.to_string())?;
            vk.verify(tbs, &s).map_err(|e| e.to_string())
        })
        .unwrap();
}

/// CBOR length heads at the 1-byte/2-byte boundaries (23/24 inline vs `0x18`,
/// 255/256 `0x18` vs `0x19`) for text (`htu`, `instance_id`): the pre-image
/// carries exactly the Worker's shortest-form head, and the proof verifies.
#[test]
fn text_lengths_at_the_cbor_head_boundaries() {
    let pk = signer().public_key_raw();
    for (len, head) in [
        (23_usize, vec![0x77]),
        (24, vec![0x78, 24]),
        (255, vec![0x78, 0xff]),
        (256, vec![0x79, 0x01, 0x00]),
    ] {
        let id = "i".repeat(len);
        let pre = canonical_pop_preimage("POST", "https://x/", b"", &id, NONCE, IAT).unwrap();
        let mut tail = head.clone();
        tail.extend_from_slice(id.as_bytes());
        assert!(pre.ends_with(&tail), "instance_id of {len}");

        let base = "https://x/";
        let htu = format!("{base}{}", "p".repeat(len - base.len()));
        assert_eq!(htu.len(), len);
        let pre = canonical_pop_preimage("POST", &htu, b"", "bnd_1", NONCE, IAT).unwrap();
        let mut field = vec![0x63, b'h', b't', b'u'];
        field.extend_from_slice(&head);
        field.extend_from_slice(htu.as_bytes());
        assert!(
            pre.windows(field.len()).any(|w| w == field.as_slice()),
            "htu of {len}"
        );
        let p = pop_header_value(&signer(), "POST", &htu, b"", &id, NONCE, IAT).unwrap();
        let mut r = req(&htu, b"");
        r.instance_id = &id;
        assert_eq!(verify_pop_header(&pk, &p, &r), Some(IAT), "{len}");
    }
}

/// The byte-string heads at the same boundaries, through the `Sig_structure`
/// payload (the pre-image is a bstr there): 23/24/255/256-byte payloads.
#[test]
fn byte_string_lengths_at_the_cbor_head_boundaries() {
    for (len, head) in [
        (23_usize, vec![0x57]),
        (24, vec![0x58, 24]),
        (255, vec![0x58, 0xff]),
        (256, vec![0x59, 0x01, 0x00]),
    ] {
        let payload = vec![0xab_u8; len];
        let sig = pop_sig_structure(&payload);
        let mut tail = head.clone();
        tail.extend_from_slice(&payload);
        assert!(sig.ends_with(&tail), "{len}");
        // array(4) "Signature1" h'a10127' h'' first.
        assert_eq!(
            &sig[..17],
            &[
                0x84, 0x6a, b'S', b'i', b'g', b'n', b'a', b't', b'u', b'r', b'e', b'1', 0x43, 0xa1,
                0x01, 0x27, 0x40
            ]
        );
    }
}

/// The public entry point admits only the uplink: the `/link` upgrade (GET) and
/// the in-band re-auth (REAUTH), each with an empty body.
#[test]
fn the_device_link_proof_admits_only_the_uplink() {
    let pk = signer().public_key_raw();
    let url = "https://api.example/v0/devices/mch_1/link?orgId=org_1&nonce=ab";
    let p = device_link_pop_header(
        &signer(),
        DeviceLinkTarget::Link { url },
        "bnd_1",
        NONCE,
        IAT,
    )
    .unwrap();
    let r = PopRequest {
        htm: "GET",
        htu: url,
        body: b"",
        instance_id: "bnd_1",
        nonce_hex: NONCE,
    };
    assert_eq!(verify_pop_header(&pk, &p, &r), Some(IAT));

    let p = device_link_pop_header(
        &signer(),
        DeviceLinkTarget::Reauth { device_id: "mch_1" },
        "bnd_1",
        NONCE,
        IAT,
    )
    .unwrap();
    let r = PopRequest {
        htm: "REAUTH",
        htu: "conspect:device-reauth:mch_1",
        body: b"",
        instance_id: "bnd_1",
        nonce_hex: NONCE,
    };
    assert_eq!(verify_pop_header(&pk, &p, &r), Some(IAT));

    for bad in [
        "https://api.example/v0/organisations/org_1/heartbeat",
        "https://api.example/v0/organisations/org_1/activate",
        "https://api.example/v0/organisations/org_1/rebind",
        "https://api.example/v0/organisations/org_1/deactivate",
        "https://api.example/v0/devices//link",
        "https://api.example/v0/devices/mch_1/link/extra",
        "wss://api.example/v0/devices/mch_1/link",
        "conspect:device-reauth:mch_1",
        "not a url",
    ] {
        assert!(
            matches!(
                device_link_pop_header(
                    &signer(),
                    DeviceLinkTarget::Link { url: bad },
                    "bnd_1",
                    NONCE,
                    IAT
                ),
                Err(PopError::Target(_))
            ),
            "{bad}"
        );
    }
    assert!(matches!(
        device_link_pop_header(
            &signer(),
            DeviceLinkTarget::Reauth { device_id: "" },
            "bnd_1",
            NONCE,
            IAT
        ),
        Err(PopError::Target(_))
    ));
}

/// The licensing loop must not send this (correct) proof until the lease fix
/// (conspect#1104): a valid proof on a licensing route advances the server
/// while the engine cannot install what it gets back.
#[test]
fn the_licensing_module_does_not_reference_the_device_link_proof() {
    let src = include_str!("heartbeat.rs");
    let code: String = src
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    for name in ["device_pop", "device_link_pop_header", "DeviceLinkTarget"] {
        assert!(!code.contains(name), "heartbeat.rs references {name}");
    }
}
