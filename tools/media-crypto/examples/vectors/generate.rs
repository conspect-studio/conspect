//! PUBLIC TEST-ONLY cross-language MG02/MC02 vectors.
//!
//! Emits a self-contained JSON document of deterministic synthetic vectors for
//! the canonical `MC02`/`MG02` wire defined by `src/lib.rs` at this commit, so
//! another language can implement the format without reading Rust.
//!
//! NOTHING HERE IS A PRODUCTION SECRET. Every key is a published constant chosen
//! for reproducibility; the Ed25519 seed and the epoch root are printed in full
//! on purpose. Never use any of these bytes outside a test.
//!
//! This fixture independently assembles bytes with fixed test inputs rather
//! than requesting a random or authority-supplied root. The current Receiver
//! verifies the results. No inputs, credential lookup, network or file I/O.
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use ed25519_dalek::{Signer, SigningKey};
use hkdf::Hkdf;
use serde_json::{json, Value};
use sha2::Sha256;

use conspect_media_crypto::{Binding, Error, ObjectId, Receiver};

const ISSUER: &[u8; 16] = b"conspect-exch-v2";
const AUDIENCE: &[u8; 16] = b"conspect-engine2";
const EPOCH_MS: u64 = 5_000;
const KA_INFO_PREFIX: &[u8] = b"exchange-MC02-aead-key\0";
const HEADER_FIXED: usize = 97;

const TRACK: &str = "video";
const PLAINTEXT: &[u8] = &[
    0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
    0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
];

fn hexs(b: &[u8]) -> String {
    hex::encode(b)
}

/// The test-only Ed25519 seed: bytes 0x00..0x1f.
fn test_seed() -> [u8; 32] {
    let mut s = [0u8; 32];
    for (i, v) in s.iter_mut().enumerate() {
        *v = u8::try_from(i).expect("0..32 fits u8");
    }
    s
}

/// The test-only epoch root: bytes 0x20..0x3f, deliberately disjoint from the
/// signing seed so the two are never confused.
fn test_root() -> [u8; 32] {
    let mut r = [0u8; 32];
    for (i, v) in r.iter_mut().enumerate() {
        *v = u8::try_from(0x20 + i).expect("0x20..0x40 fits u8");
    }
    r
}

fn binding() -> Binding {
    Binding {
        booking: [0x44; 16],
        taker: [0x55; 16],
        feed: [0x22; 16],
        version: [0x11; 16],
        engine: [0x66; 16],
        publisher: [0x33; 16],
        generation: 1,
        publisher_generation: 1,
    }
}

/// Build the exact 200-byte signed body and append the 64-byte signature.
fn build_grant(
    signer: &SigningKey,
    b: &Binding,
    epoch: u64,
    issued: u64,
    expiry: u64,
    root: &[u8; 32],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(200);
    body.extend(b"MG02");
    body.extend(ISSUER);
    body.extend(AUDIENCE);
    body.extend(b.booking);
    body.extend(b.taker);
    body.extend(b.feed);
    body.extend(b.version);
    body.extend(b.engine);
    body.extend(b.publisher);
    body.extend(b.generation.to_be_bytes());
    body.extend(b.publisher_generation.to_be_bytes());
    body.extend(epoch.to_be_bytes());
    body.extend(issued.to_be_bytes());
    body.extend(expiry.to_be_bytes());
    body.extend(root);
    assert_eq!(
        body.len(),
        200,
        "the signed preimage must be exactly 200 bytes"
    );
    let mut wire = body.clone();
    wire.extend(signer.sign(&body).to_bytes());
    wire
}

/// The HKDF info actually used for a track subkey.
fn ka_info(version: [u8; 16], publisher: [u8; 16], epoch: u64, track: &str) -> Vec<u8> {
    let mut info = Vec::from(KA_INFO_PREFIX);
    info.extend(version);
    info.extend(publisher);
    info.extend(epoch.to_be_bytes());
    info.push(u8::try_from(track.len()).expect("track <= 64"));
    info.extend(track.as_bytes());
    info
}

fn nonce_bytes(generation: u32, counter: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[..4].copy_from_slice(&generation.to_be_bytes());
    out[4..].copy_from_slice(&counter.to_be_bytes());
    out
}

/// Build one MC02 object exactly as `Publisher::encrypt` does.
fn build_object(
    root: &[u8; 32],
    b: &Binding,
    epoch: u64,
    counter: u64,
    id: &ObjectId,
) -> (Vec<u8>, Vec<u8>) {
    let track = id.track.as_str();
    let mut header = Vec::with_capacity(HEADER_FIXED + track.len());
    header.extend(b"MC02");
    header.extend(b.version);
    header.extend(b.feed);
    header.extend(b.publisher);
    header.extend(epoch.to_be_bytes());
    header.extend(b.publisher_generation.to_be_bytes());
    header.extend(counter.to_be_bytes());
    header.extend(id.group.to_be_bytes());
    header.extend(id.object.to_be_bytes());
    header.extend(id.captured_ms.to_be_bytes());
    header.push(u8::try_from(track.len()).expect("track <= 64"));
    header.extend(track.as_bytes());
    assert_eq!(header.len(), HEADER_FIXED + track.len());

    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(None, root)
        .expand(&ka_info(b.version, b.publisher, epoch, track), &mut key)
        .expect("hkdf expand");
    let cipher = Aes256Gcm::new_from_slice(&key).expect("32-byte key");
    let sealed = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes(b.publisher_generation, counter)),
            Payload {
                msg: PLAINTEXT,
                aad: &header,
            },
        )
        .expect("seal");
    let mut wire = header.clone();
    wire.extend(&sealed);
    (header, wire)
}

fn outcome<T>(r: &conspect_media_crypto::Result<T>) -> &'static str {
    match r {
        Ok(_) => "Ok",
        Err(Error::Invalid) => "Err(Invalid)",
        Err(Error::Denied) => "Err(Denied)",
        Err(Error::Expired) => "Err(Expired)",
        Err(Error::Replay) => "Err(Replay)",
        Err(Error::Crypto) => "Err(Crypto)",
        Err(Error::Capacity) => "Err(Capacity)",
        Err(Error::GenerationOverflow) => "Err(GenerationOverflow)",
    }
}

fn fields(bytes: &[u8], layout: &[(&str, usize)]) -> Vec<Value> {
    let mut offset = 0;
    let fields=layout.iter().map(|&(field,size)| {
        let value=json!({"field":field,"offset":offset,"size":size,"value_hex":hexs(&bytes[offset..offset+size])});
        offset+=size;
        value
    }).collect();
    assert_eq!(offset, bytes.len());
    fields
}

pub fn document() -> Value {
    let signer = SigningKey::from_bytes(&test_seed());
    let verifying = signer.verifying_key();
    let root = test_root();
    let b = binding();

    // Canonical clock: now inside epoch 360_000_000, issued and expiry inside it.
    let issued: u64 = 1_800_000_000_120;
    let epoch = issued / EPOCH_MS;
    let epoch_start = epoch * EPOCH_MS;
    let epoch_end = epoch_start + EPOCH_MS;
    let expiry: u64 = epoch_end - 1_000;
    let max_age: u64 = 1_000;
    let uncertainty: u64 = 20;

    let grant = build_grant(&signer, &b, epoch, issued, expiry, &root);
    assert_eq!(grant.len(), 264);

    // ---- MG02 must be accepted by the canonical crate with these identities.
    let accepted = Receiver::accept(&verifying, b, &grant, issued, max_age, uncertainty);
    let accept_state = outcome(&accepted);
    let mut receiver = accepted.expect("the canonical MG02 vector must be accepted");
    let first = ObjectId {
        track: TRACK.into(),
        group: 1,
        object: 7,
        captured_ms: 1_800_000_000_500,
    };
    let second = ObjectId {
        track: TRACK.into(),
        group: 1,
        object: 8,
        captured_ms: 1_800_000_000_600,
    };
    let (header, wire) = build_object(&root, &b, epoch, 1, &first);
    let (_, wire2) = build_object(&root, &b, epoch, 2, &second);
    let now = first.captured_ms + 60;
    let opened = receiver.decrypt(&wire, &first, now);
    assert_eq!(opened.as_deref(), Ok(PLAINTEXT));
    let mut probes = Vec::new();
    let mut probe = |case: &str, wire: &[u8], now: u64, age: u64, unc: u64| {
        probes.push(json!({"case":case,"wire_hex":hexs(wire),"now_ms":now,"max_age_ms":age,"uncertainty_ms":unc,
            "observed":outcome(&Receiver::accept(&verifying,b,wire,now,age,unc))}));
    };
    probe(
        "issued == epoch_start (start is INCLUSIVE)",
        &build_grant(&signer, &b, epoch, epoch_start, epoch_end, &root),
        epoch_start,
        max_age,
        uncertainty,
    );
    probe(
        "issued == epoch_start - 1 (previous epoch)",
        &build_grant(&signer, &b, epoch, epoch_start - 1, epoch_end, &root),
        epoch_start,
        max_age,
        uncertainty,
    );
    probe(
        "expiry == epoch_end (exclusive bound)",
        &build_grant(&signer, &b, epoch, issued, epoch_end, &root),
        issued,
        max_age,
        uncertainty,
    );
    probe(
        "expiry == epoch_end + 1",
        &build_grant(&signer, &b, epoch, issued, epoch_end + 1, &root),
        issued,
        max_age,
        uncertainty,
    );
    probe(
        "expiry == now + uncertainty (equality is already expired)",
        &build_grant(&signer, &b, epoch, issued, issued + uncertainty, &root),
        issued,
        max_age,
        uncertainty,
    );
    probe(
        "expiry == now + uncertainty + 1",
        &build_grant(&signer, &b, epoch, issued, issued + uncertainty + 1, &root),
        issued,
        max_age,
        uncertainty,
    );
    probe(
        "expiry == now (zero TTL)",
        &build_grant(&signer, &b, epoch, issued, issued, &root),
        issued,
        max_age,
        uncertainty,
    );
    probe(
        "issued == now + 1 (future issuance)",
        &build_grant(&signer, &b, epoch, issued + 1, expiry, &root),
        issued,
        max_age,
        uncertainty,
    );
    probe(
        "now == epoch_end (the clock crossed the boundary)",
        &build_grant(&signer, &b, epoch, issued, epoch_end, &root),
        epoch_end,
        max_age,
        uncertainty,
    );
    probe(
        "stale epoch (previous epoch number, self-consistent grant)",
        &build_grant(
            &signer,
            &b,
            epoch - 1,
            epoch_start - EPOCH_MS,
            epoch_start,
            &root,
        ),
        epoch_start,
        max_age,
        uncertainty,
    );
    probe(
        "max_age == EPOCH_MS (5000, the documented ceiling)",
        &build_grant(&signer, &b, epoch, epoch_start, epoch_end, &root),
        epoch_start,
        EPOCH_MS,
        0,
    );
    probe(
        "max_age == EPOCH_MS + 1",
        &build_grant(&signer, &b, epoch, epoch_start, epoch_end, &root),
        epoch_start,
        EPOCH_MS + 1,
        0,
    );
    probe(
        "uncertainty == EPOCH_MS - 1 at the epoch start",
        &build_grant(&signer, &b, epoch, epoch_start, epoch_end, &root),
        epoch_start,
        EPOCH_MS,
        EPOCH_MS - 1,
    );
    probe(
        "uncertainty == EPOCH_MS",
        &build_grant(&signer, &b, epoch, epoch_start, epoch_end, &root),
        epoch_start,
        EPOCH_MS,
        EPOCH_MS,
    );

    // Structural rejections around the 200-byte preimage.
    let mut tampered = grant.clone();
    tampered[168] ^= 0x01; // one byte of the epoch root inside the signed body
    let tamper_state = outcome(&Receiver::accept(
        &verifying,
        b,
        &tampered,
        issued,
        max_age,
        uncertainty,
    ));
    let mut long = grant.clone();
    long.push(0x00);
    let long_state = outcome(&Receiver::accept(
        &verifying,
        b,
        &long,
        issued,
        max_age,
        uncertainty,
    ));

    assert_eq!(tamper_state, "Err(Denied)");
    assert_eq!(long_state, "Err(Invalid)");
    let mut objects = Vec::new();
    let fresh = || {
        Receiver::accept(&verifying, b, &grant, issued, max_age, uncertainty)
            .expect("public test grant")
    };
    let mut check = |r: &mut Receiver,
                     case: &str,
                     bytes: &[u8],
                     id: &ObjectId,
                     time: u64,
                     sequence: &str| {
        let result = r.decrypt(bytes, id, time);
        if let Ok(plain) = &result {
            assert_eq!(plain.as_slice(), PLAINTEXT);
        }
        objects.push(json!({"case":case,"receiver":sequence,"wire_hex":hexs(bytes),"now_ms":time,
            "track":id.track,"group":id.group,"object":id.object,"captured_ms":id.captured_ms,"observed":outcome(&result)}));
    };
    let t = first.captured_ms;
    for (case, time) in [
        ("captured == now + uncertainty", t - uncertainty),
        ("captured == now + uncertainty + 1", t - uncertainty - 1),
        ("age + uncertainty == max_age", t + max_age - uncertainty),
        (
            "age + uncertainty == max_age + 1",
            t + max_age - uncertainty + 1,
        ),
    ] {
        check(&mut fresh(), case, &wire, &first, time, "fresh");
    }
    let mut replay = fresh();
    check(&mut replay, "first delivery", &wire, &first, now, "ordered");
    check(
        &mut replay,
        "same counter again",
        &wire,
        &first,
        now + 1,
        "ordered",
    );
    check(
        &mut replay,
        "higher counter after replay",
        &wire2,
        &second,
        second.captured_ms + 61,
        "ordered",
    );
    let mut wrong = wire.clone();
    wrong[80..88].copy_from_slice(&8u64.to_be_bytes());
    check(
        &mut fresh(),
        "transport object mismatch",
        &wrong,
        &first,
        now,
        "fresh",
    );
    for (case, at) in [
        ("changed seal counter", 64),
        ("changed ciphertext", header.len()),
        ("changed tag", wire.len() - 1),
    ] {
        let mut bytes = wire.clone();
        bytes[at] ^= 1;
        check(&mut fresh(), case, &bytes, &first, now, "fresh");
    }
    let body = &grant[..200];
    let sealed = &wire[header.len()..];
    let (ciphertext, tag) = sealed.split_at(sealed.len() - 16);
    let grant_fields = fields(
        body,
        &[
            ("magic", 4),
            ("issuer", 16),
            ("audience", 16),
            ("booking", 16),
            ("taker", 16),
            ("feed", 16),
            ("version", 16),
            ("engine", 16),
            ("publisher", 16),
            ("authorization_generation", 8),
            ("publisher_generation", 4),
            ("epoch", 8),
            ("issued_ms", 8),
            ("expiry_ms", 8),
            ("epoch_root_key", 32),
        ],
    );
    let object_fields = fields(
        &header,
        &[
            ("magic", 4),
            ("version", 16),
            ("feed", 16),
            ("publisher", 16),
            ("epoch", 8),
            ("publisher_generation", 4),
            ("seal_counter", 8),
            ("moq_group", 8),
            ("moq_object", 8),
            ("captured_ms", 8),
            ("track_len_then_name", 1 + TRACK.len()),
        ],
    );
    let clock =
        |time: u64| json!({"now_ms":time,"max_age_ms":max_age,"uncertainty_ms":uncertainty});
    let mg02 = json!({
        "wire_bytes":grant.len(),"wire_hex":hexs(&grant),"body_bytes":body.len(),"body_hex":hexs(body),
        "signature_bytes":64,"signature_hex":hexs(&grant[200..]),"sign_preimage":"Ed25519 signs body bytes directly, no context or prehash",
        "epoch":epoch,"epoch_start_ms":epoch_start,"epoch_end_ms":epoch_end,"issued_ms":issued,"expiry_ms":expiry,"ttl_ms":expiry-issued,"field_offsets":grant_fields
    });
    let mc02 = json!({
        "track":TRACK,"track_bytes":TRACK.len(),"kdf":"HKDF-SHA256, no salt, epoch root as IKM, 32-byte output; info = exchange-MC02-aead-key + NUL + version16 + publisher16 + epoch8BE + track_len1 + track_utf8",
        "kdf_info_hex":hexs(&ka_info(b.version,b.publisher,epoch,TRACK)),"nonce":"publisher_generation4BE || seal_counter8BE","nonce_hex":hexs(&nonce_bytes(b.publisher_generation,1)),
        "aad":"entire header through track name","field_offsets":object_fields,"plaintext_bytes":PLAINTEXT.len(),"plaintext_hex":hexs(PLAINTEXT),
        "aad_bytes":header.len(),"aad_hex":hexs(&header),"ciphertext_bytes":ciphertext.len(),"ciphertext_hex":hexs(ciphertext),"tag_bytes":tag.len(),"tag_hex":hexs(tag),
        "wire_bytes":wire.len(),"wire_hex":hexs(&wire),"second_object_wire_hex":hexs(&wire2),"decrypt_clock":clock(now)
    });
    json!({
        "warning":"PUBLIC TEST ONLY. All keys and identities are synthetic. Never use these values in production.",
        "producer":{"crate":"conspect-media-crypto","format":"MC02/MG02 v2, big-endian integers, AES-256-GCM","epoch_ms":EPOCH_MS,"header_fixed_bytes":HEADER_FIXED,"grant_body_bytes":200,"grant_signature_bytes":64,"paid_delivery_enabled":false},
        "test_key_material":{"note":"TEST ONLY: public constants; seed 00..1f, root 20..3f","ed25519_seed_hex":hexs(&test_seed()),"ed25519_public_key_hex":hexs(verifying.as_bytes()),"epoch_root_hex":hexs(&root)},
        "mg02_identities":{"issuer_ascii":"conspect-exch-v2","issuer_hex":hexs(ISSUER),"issuer_bytes":16,"audience_ascii":"conspect-engine2","audience_hex":hexs(AUDIENCE),"audience_bytes":16,"booking_hex":hexs(&b.booking),"taker_hex":hexs(&b.taker),"feed_hex":hexs(&b.feed),"version_hex":hexs(&b.version),"engine_hex":hexs(&b.engine),"publisher_hex":hexs(&b.publisher),"authorization_generation":b.generation,"publisher_generation":b.publisher_generation},
        "mg02":mg02,"mc02":mc02,
        "mg02_verification":{"canonical_accept":accept_state,"canonical_decrypt":outcome(&opened),"plaintext_matches":true,"tampered_root_byte_in_signed_body":tamper_state,"tampered_wire_hex":hexs(&tampered),"wire_265_bytes":long_state,"long_wire_hex":hexs(&long),"accept_clock":clock(issued)},
        "mg02_clock_probes":probes,"mc02_clock_probes":objects,
        "clock_semantics":"Unix milliseconds. Each MG02 case uses its own clock. MC02 cases accept canonical MG02 with accept_clock first; fresh means a new receiver per case. Reuse one receiver for ordered cases in array order."
    })
}
