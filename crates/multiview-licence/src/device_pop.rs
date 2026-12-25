//! The device proof-of-possession wire the backend verifies (ADR-0042).
//!
//! Byte-for-byte the Worker's encoder and verifier (conspect-studio/web
//! `apps/signer/src/device-pop.ts`), pinned by its golden vectors
//! (`tests/heartbeat_pop_golden.rs`). Used by the engine uplink's `/link`
//! upgrade and in-band re-auth.
//!
//! The licensing loop in [`crate::heartbeat`] still sends its older, incorrect
//! encoding ([`crate::heartbeat::pop_header_value`]) on purpose: switching it is
//! held until the engine can also install the lease the backend returns (see
//! ADR-I007, amendment), because a proof that succeeds while the install fails
//! leaves the server and engine disagreeing.

use base64::Engine as _;

use crate::heartbeat::{
    cbor_bstr, cbor_head, cbor_tstr, cbor_uint, nonce_hex_to_raw, sha256_body, DeviceSigner,
    PopError,
};

/// The deterministic-CBOR **device-PoP pre-image** the server recomputes and the
/// signature covers (ADR-0042): a canonical `map(6)` binding `htm`, `htu`,
/// `body_sha256`, `instance_id`, `nonce` and `iat`, keys in RFC 8949 §4.2.1 order
/// (by encoded-key bytes: shorter keys first, then bytewise), so the bytes are
/// `htm | htu | iat | nonce | body_sha256 | instance_id`. `htm` is the upper-case
/// HTTP method, `htu` the full request URL **including its query**; `body_sha256`
/// and `nonce` are CBOR **byte strings** (raw 32 bytes each, the nonce decoded from
/// its 64-hex form); `iat` an unsigned int (epoch **seconds**, the server checks
/// ±60 s). Byte-for-byte the Worker's `buildDevicePopPreImage`, pinned by its
/// golden vectors (`tests/fixtures/device-pop-golden-vectors.json`).
///
/// # Errors
/// [`PopError::Nonce`] if `nonce_hex` is not 64 lower-case hex.
pub fn canonical_pop_preimage(
    htm: &str,
    htu: &str,
    body: &[u8],
    instance_id: &str,
    nonce_hex: &str,
    iat: i64,
) -> Result<Vec<u8>, PopError> {
    canonical_pop_preimage_from_hash(htm, htu, &sha256_body(body), instance_id, nonce_hex, iat)
}

/// [`canonical_pop_preimage`] over an already computed body hash (the golden
/// vectors carry the hash, not the body).
///
/// # Errors
/// [`PopError::Nonce`] if `nonce_hex` is not 64 lower-case hex.
pub fn canonical_pop_preimage_from_hash(
    htm: &str,
    htu: &str,
    body_sha256: &[u8; 32],
    instance_id: &str,
    nonce_hex: &str,
    iat: i64,
) -> Result<Vec<u8>, PopError> {
    let nonce_raw = nonce_hex_to_raw(nonce_hex)?;
    let mut out = Vec::with_capacity(160 + htu.len());
    cbor_head(&mut out, 5, 6); // map(6), keys in canonical order
    cbor_tstr(&mut out, "htm");
    cbor_tstr(&mut out, htm);
    cbor_tstr(&mut out, "htu");
    cbor_tstr(&mut out, htu);
    cbor_tstr(&mut out, "iat");
    cbor_uint(&mut out, iat);
    cbor_tstr(&mut out, "nonce");
    cbor_bstr(&mut out, &nonce_raw);
    cbor_tstr(&mut out, "body_sha256");
    cbor_bstr(&mut out, body_sha256);
    cbor_tstr(&mut out, "instance_id");
    cbor_tstr(&mut out, instance_id);
    Ok(out)
}

/// The `htu` the server binds: the request URL as the Worker reads it
/// (`c.req.url`), i.e. WHATWG-serialised: scheme and host lower-cased, the
/// default port dropped, an empty path as `/`, the query kept, any fragment
/// dropped (a fragment never reaches the server). A non-URL target (the in-band
/// re-auth `conspect:device-reauth:<id>`) is used verbatim.
#[must_use]
pub fn pop_htu(target: &str) -> String {
    match url::Url::parse(target) {
        Ok(mut u) if u.scheme() == "https" || u.scheme() == "http" => {
            u.set_fragment(None);
            u.to_string()
        }
        _ => target.to_owned(),
    }
}

/// The `COSE_Sign1` protected header bytes: the canonical map `{1: -8}`
/// (alg = `EdDSA`).
const POP_PROTECTED: [u8; 3] = [0xa1, 0x01, 0x27];
/// The unprotected-header label carrying the device-claimed `iat` (seconds).
const POP_IAT_LABEL: u64 = 256;

/// The RFC 9052 §4.4 `Sig_structure` the device key signs:
/// `["Signature1", protected {1:-8}, external_aad h'', payload = pre-image]`.
#[must_use]
pub fn pop_sig_structure(preimage: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + preimage.len());
    cbor_head(&mut out, 4, 4);
    cbor_tstr(&mut out, "Signature1");
    cbor_bstr(&mut out, &POP_PROTECTED);
    cbor_bstr(&mut out, b"");
    cbor_bstr(&mut out, preimage);
    out
}

/// Build the `Conspect-Device-PoP` header value: **standard base64** (RFC 4648
/// §4) of the untagged `COSE_Sign1`
/// `[h'a10127', {256: iat}, nil, signature]`. The payload is **detached** (nil):
/// the server recomputes the [`canonical_pop_preimage`] from the actual request
/// and verifies the Ed25519 signature over its [`pop_sig_structure`]. Byte-for-byte
/// the Worker's `encodeDevicePopProof` (ADR-0042).
///
/// # Errors
/// [`PopError::Nonce`] if `nonce_hex` is malformed.
pub fn pop_header_value(
    signer: &dyn DeviceSigner,
    htm: &str,
    htu: &str,
    body: &[u8],
    instance_id: &str,
    nonce_hex: &str,
    iat: i64,
) -> Result<String, PopError> {
    let htu = pop_htu(htu);
    let preimage = canonical_pop_preimage(htm, &htu, body, instance_id, nonce_hex, iat)?;
    let signature = signer.sign(&pop_sig_structure(&preimage));
    let mut out = Vec::with_capacity(96);
    cbor_head(&mut out, 4, 4);
    cbor_bstr(&mut out, &POP_PROTECTED);
    cbor_head(&mut out, 5, 1);
    cbor_head(&mut out, 0, POP_IAT_LABEL);
    cbor_uint(&mut out, iat);
    out.push(0xf6); // nil: the detached payload
    cbor_bstr(&mut out, &signature);
    Ok(base64::engine::general_purpose::STANDARD.encode(out))
}

/// Verify a `Conspect-Device-PoP` header the way the server does: decode the
/// detached `COSE_Sign1`, check its exact shape (`{1:-8}`, `{256: iat}`, nil, 64-byte
/// signature), recompute the pre-image from the given request facts and the
/// presented `iat`, and verify the Ed25519 signature over its `Sig_structure`.
/// Returns the proof's `iat` on success. Freshness and nonce burning are the
/// server's; this is the shared reference check (tests, fakes).
#[must_use]
pub fn verify_pop_header(
    device_public_key: &[u8; 32],
    header: &str,
    request: &PopRequest<'_>,
) -> Option<i64> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(header)
        .ok()?;
    let rest = bytes.strip_prefix(&[0x84, 0x43, 0xa1, 0x01, 0x27, 0xa1, 0x19, 0x01, 0x00][..])?;
    let (iat, rest) = read_cbor_uint(rest)?;
    let sig = rest.strip_prefix(&[0xf6, 0x58, 0x40][..])?;
    let sig: [u8; 64] = sig.try_into().ok()?;
    let iat = i64::try_from(iat).ok()?;
    let pre = canonical_pop_preimage(
        request.htm,
        &pop_htu(request.htu),
        request.body,
        request.instance_id,
        request.nonce_hex,
        iat,
    )
    .ok()?;
    let vk = ed25519_dalek::VerifyingKey::from_bytes(device_public_key).ok()?;
    vk.verify_strict(
        &pop_sig_structure(&pre),
        &ed25519_dalek::Signature::from_bytes(&sig),
    )
    .ok()?;
    Some(iat)
}

/// The request facts a device-PoP proof is bound to.
#[derive(Debug, Clone, Copy)]
pub struct PopRequest<'a> {
    /// Upper-case HTTP method (or `REAUTH`).
    pub htm: &'a str,
    /// The full request URL including its query (or the re-auth target).
    pub htu: &'a str,
    /// The request body.
    pub body: &'a [u8],
    /// The binding (instance) id.
    pub instance_id: &'a str,
    /// The 64-hex challenge nonce.
    pub nonce_hex: &'a str,
}

/// Read one shortest-form CBOR unsigned integer; the remaining bytes.
fn read_cbor_uint(b: &[u8]) -> Option<(u64, &[u8])> {
    let (&first, rest) = b.split_first()?;
    if first >> 5 != 0 {
        return None;
    }
    let ai = first & 0x1f;
    let n = match ai {
        0..=23 => return Some((u64::from(ai), rest)),
        24 => 1,
        25 => 2,
        26 => 4,
        27 => 8,
        _ => return None,
    };
    let (num, rest) = (rest.get(..n)?, rest.get(n..)?);
    let v = num.iter().fold(0u64, |acc, &x| (acc << 8) | u64::from(x));
    Some((v, rest))
}
