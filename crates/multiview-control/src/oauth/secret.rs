//! Token material: 256-bit values from the OS CSPRNG, kept only as digests.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use super::OAuthError;

/// Random bytes in every code, token, request id and pepper.
const SECRET_BYTES: usize = 32;
const ID_BYTES: usize = 16;
const TAG_BYTES: usize = 16;

/// `N` bytes from the OS CSPRNG.
fn random<const N: usize>() -> Result<[u8; N], OAuthError> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).map_err(|_| OAuthError::Unavailable)?;
    Ok(bytes)
}

/// A SHA-256 or HMAC-SHA256 digest of a secret. Compared in constant time.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest([u8; 32]);

impl Digest {
    /// The digest of a 256-bit random value (no slow KDF is needed).
    pub(crate) fn of(secret: &str) -> Self {
        use sha2::Digest as _;
        Self(Sha256::digest(secret.as_bytes()).into())
    }

    /// The bytes, as a map key. Looking up a digest leaks nothing about the
    /// secret it was made from.
    pub(crate) const fn key(self) -> [u8; 32] {
        self.0
    }
}

impl PartialEq for Digest {
    fn eq(&self, other: &Self) -> bool {
        self.0.ct_eq(&other.0).into()
    }
}

impl Eq for Digest {}

/// Never print a digest: a verifier allows an offline guess of a weak secret.
impl std::fmt::Debug for Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Digest(..)")
    }
}

impl From<Digest> for String {
    fn from(digest: Digest) -> Self {
        URL_SAFE_NO_PAD.encode(digest.0)
    }
}

impl TryFrom<String> for Digest {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        URL_SAFE_NO_PAD
            .decode(text)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .map(Self)
            .ok_or("invalid digest")
    }
}

/// A random HMAC key: the OAuth pepper, or the key that tags refresh tokens.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MacKey(Digest);

impl std::fmt::Debug for MacKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MacKey(..)")
    }
}

impl MacKey {
    /// A fresh random key.
    pub(crate) fn generate() -> Result<Self, OAuthError> {
        random().map(|bytes| Self(Digest(bytes)))
    }

    /// HMAC-SHA256 of `data` under this key.
    fn mac(&self, data: &[u8]) -> Result<[u8; 32], OAuthError> {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0 .0)
            .map_err(|_| OAuthError::Unavailable)?;
        mac.update(data);
        Ok(mac.finalize().into_bytes().into())
    }

    /// The parent-secret verifier: HMAC-SHA256 of the secret under the pepper.
    /// `None` never happens in practice (HMAC takes any key length); a caller
    /// treats it as "no verifier", which matches no grant.
    pub(crate) fn verifier(&self, secret: &str) -> Option<Digest> {
        self.mac(secret.as_bytes()).ok().map(Digest)
    }
}

/// A fresh 256-bit value as base64url (code, access token, request id).
pub(crate) fn generate() -> Result<String, OAuthError> {
    random::<SECRET_BYTES>().map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
}

/// The id of one connected app. Not secret: it names the grant in audit
/// entries, idempotency scopes and rate-limit buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct GrantId([u8; ID_BYTES]);

impl GrantId {
    /// A fresh random id.
    pub(crate) fn generate() -> Result<Self, OAuthError> {
        random().map(Self)
    }

    /// Parse the 32-digit lower-case form that [`std::fmt::Display`] writes.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let id = Self(uuid::Uuid::try_parse(text).ok()?.into_bytes());
        (id.to_string() == text).then_some(id)
    }

    /// The namespaced principal id, `oauth:<id>`.
    #[must_use]
    pub fn key_id(&self) -> String {
        format!("{}{self}", crate::auth::GRANT_KEY_PREFIX)
    }
}

impl std::fmt::Display for GrantId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", uuid::Uuid::from_bytes(self.0).simple())
    }
}

impl From<GrantId> for String {
    fn from(id: GrantId) -> Self {
        id.to_string()
    }
}

impl TryFrom<String> for GrantId {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text).ok_or("invalid grant id")
    }
}

/// A fresh refresh token for `grant`: 256 random bits, the grant id, and a tag
/// proving that this server issued it. The tag lets a retired token be
/// recognised, and its grant revoked, without a list of every past digest;
/// a made-up token naming a known grant id revokes nothing.
pub(crate) fn refresh_token(key: &MacKey, grant: GrantId) -> Result<String, OAuthError> {
    let mut bytes = random::<SECRET_BYTES>()?.to_vec();
    bytes.extend_from_slice(&grant.0);
    let tag = key.mac(&bytes)?;
    bytes.extend(tag.iter().take(TAG_BYTES));
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// The grant a refresh token was issued for, or `None` when this server did
/// not issue it.
pub(crate) fn refresh_grant(key: &MacKey, token: &str) -> Option<GrantId> {
    let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
    let (body, tag) = bytes.split_at_checked(SECRET_BYTES + ID_BYTES)?;
    let expected = key.mac(body).ok()?;
    let expected = expected.get(..TAG_BYTES)?;
    if !bool::from(tag.ct_eq(expected)) {
        return None;
    }
    body.get(SECRET_BYTES..)?.try_into().ok().map(GrantId)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn generated_values_are_256_bit_and_distinct() {
        let (a, b) = (generate().unwrap(), generate().unwrap());
        assert_ne!(a, b);
        assert_eq!(URL_SAFE_NO_PAD.decode(&a).unwrap().len(), 32);
    }

    #[test]
    fn refresh_tokens_name_their_grant_only_under_the_issuing_key() {
        let key = MacKey::generate().unwrap();
        let id = GrantId::generate().unwrap();
        let token = refresh_token(&key, id).unwrap();
        assert_eq!(refresh_grant(&key, &token), Some(id));
        assert_eq!(refresh_grant(&MacKey::generate().unwrap(), &token), None);
        // A made-up token that names the known id carries no valid tag.
        let mut forged = URL_SAFE_NO_PAD.decode(&token).unwrap();
        forged[0] ^= 1;
        assert_eq!(refresh_grant(&key, &URL_SAFE_NO_PAD.encode(forged)), None);
        for junk in ["", "x", "!!", &token[..20]] {
            assert_eq!(refresh_grant(&key, junk), None);
        }
    }

    #[test]
    fn debug_output_hides_digests_and_keys() {
        assert_eq!(format!("{:?}", Digest::of("x")), "Digest(..)");
        assert_eq!(format!("{:?}", MacKey::generate().unwrap()), "MacKey(..)");
    }

    #[test]
    fn grant_ids_have_one_spelling() {
        let id = GrantId::generate().unwrap();
        assert_eq!(GrantId::parse(&id.to_string()), Some(id));
        assert_eq!(id.key_id(), format!("oauth:{id}"));
        assert_eq!(GrantId::parse(&id.to_string().to_uppercase()), None);
        assert_eq!(GrantId::parse("../etc"), None);
    }
}
