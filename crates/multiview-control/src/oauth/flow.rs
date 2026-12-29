//! Sign-ins in progress: pending requests and one-time codes. Memory only.
//!
//! Times are monotonic, so a wall-clock step cannot lengthen a code's life.

use std::collections::HashMap;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use subtle::ConstantTimeEq as _;

use super::redirect::Redirect;
use super::secret::{self, Digest};
use super::table::{Access, Approval, Caller, Client, Parent};
use super::OAuthError;

/// Most sign-in pages open at once.
pub(crate) const MAX_PENDING: usize = 1024;
/// Most codes waiting to be exchanged.
pub(crate) const MAX_CODES: usize = 256;
/// How long the operator has to complete the page.
pub const PENDING_TTL: Duration = Duration::from_secs(5 * 60);
/// How long the app has to exchange its code.
pub const CODE_TTL: Duration = Duration::from_secs(60);

/// A validated authorization request. The page's POST can change none of it.
#[derive(Clone)]
pub(crate) struct Pending {
    /// The app.
    pub client: Client,
    /// Where the browser returns to.
    pub redirect: Redirect,
    /// PKCE `S256` challenge.
    pub challenge: String,
    /// The requested resource.
    pub resource: String,
    /// The app's `state`, returned verbatim.
    pub state: Option<String>,
    /// Set when the request is first stored; a retry keeps it.
    pub expires_at: Duration,
}

/// `state` belongs to the app: never print it.
impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending")
            .field("client", &self.client.label())
            .finish_non_exhaustive()
    }
}

struct Code {
    pending: Pending,
    parent: Parent,
    access: Access,
    expires_at: Duration,
}

/// What the app presents at the token endpoint.
pub(crate) struct Redemption {
    /// The code.
    pub code: String,
    /// The app.
    pub caller: Caller,
    /// The redirect URI of the authorization request.
    pub redirect_uri: String,
    /// PKCE verifier.
    pub verifier: String,
    /// The resource the token is for.
    pub resource: String,
}

#[derive(Default)]
pub(crate) struct Flow {
    pending: HashMap<[u8; 32], Pending>,
    codes: HashMap<[u8; 32], Code>,
    /// The code presented last. Codes are spent one at a time, so this covers
    /// the time between spending a code and publishing the grant it opens.
    presented: Option<([u8; 32], Client)>,
}

impl Flow {
    /// Store a pending request under a new single-use id.
    pub(crate) fn begin(&mut self, pending: Pending, now: Duration) -> Result<String, OAuthError> {
        self.pending.retain(|_, p| now < p.expires_at);
        if self.pending.len() >= MAX_PENDING {
            return Err(OAuthError::Full);
        }
        let id = secret::generate()?;
        self.pending.insert(Digest::of(&id).key(), pending);
        Ok(id)
    }

    /// Take a pending request. Its id works once.
    pub(crate) fn take(&mut self, id: &str, now: Duration) -> Option<Pending> {
        self.pending
            .remove(&Digest::of(id).key())
            .filter(|p| now < p.expires_at)
    }

    /// Codes that may still become grants.
    pub(crate) fn outstanding(&mut self, now: Duration) -> usize {
        self.codes.retain(|_, c| now < c.expires_at);
        self.codes.len()
    }

    /// Issue the code for an approved request.
    pub(crate) fn approve(
        &mut self,
        pending: Pending,
        parent: Parent,
        access: Access,
        now: Duration,
    ) -> Result<String, OAuthError> {
        if self.outstanding(now) >= MAX_CODES {
            return Err(OAuthError::Full);
        }
        let code = secret::generate()?;
        self.codes.insert(
            Digest::of(&code).key(),
            Code {
                pending,
                parent,
                access,
                expires_at: now.saturating_add(CODE_TTL),
            },
        );
        Ok(code)
    }

    /// Whether `code` waits here or is just being exchanged, and `caller` can
    /// use it up.
    pub(crate) fn knows(&self, code: Digest, caller: &Caller) -> bool {
        let waiting = self.codes.get(&code.key()).map(|c| &c.pending.client);
        let presented = self.presented.as_ref();
        waiting
            .or(presented.and_then(|(key, client)| (*key == code.key()).then_some(client)))
            .is_some_and(|client| client.spends(caller))
    }

    /// Spend a code. Any presentation spends it, also one that fails a check.
    /// The exception is a registered app's code without that app's secret:
    /// then nothing changes.
    pub(crate) fn redeem(&mut self, request: &Redemption, now: Duration) -> Option<Approval> {
        let key = Digest::of(&request.code).key();
        if !self.codes.get(&key)?.pending.client.spends(&request.caller) {
            return None;
        }
        let code = self.codes.remove(&key)?;
        self.presented = Some((key, code.pending.client.clone()));
        let bound = now < code.expires_at
            && code.pending.client.is(&request.caller)
            && request.redirect_uri == code.pending.redirect.as_requested()
            && request.resource == code.pending.resource
            && verifier_matches(&request.verifier, &code.pending.challenge);
        bound.then_some(Approval {
            client: code.pending.client,
            parent: code.parent,
            access: code.access,
        })
    }
}

/// RFC 7636 section 4.6, `S256` only.
fn verifier_matches(verifier: &str, challenge: &str) -> bool {
    use sha2::Digest as _;
    let well_formed = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    let computed = URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()));
    well_formed && computed.as_bytes().ct_eq(challenge.as_bytes()).into()
}

/// Whether `challenge` can be an `S256` challenge: 32 bytes of base64url.
#[must_use]
pub(crate) fn valid_challenge(challenge: &str) -> bool {
    URL_SAFE_NO_PAD
        .decode(challenge)
        .is_ok_and(|bytes| bytes.len() == 32)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::table::Table;
    use super::super::testing::{pending, Keys, CHALLENGE, CLIENT, REDIRECT, RESOURCE, VERIFIER};
    use super::*;
    use crate::auth::Role;

    const NOW: Duration = Duration::from_secs(1000);

    fn parent() -> Parent {
        let table = Table::create().unwrap();
        Keys::default().set(table.pepper(), "op", "secret", Role::Operator)
    }

    fn redemption(code: &str) -> Redemption {
        Redemption {
            code: code.to_owned(),
            caller: Caller::Public(CLIENT.to_owned()),
            redirect_uri: REDIRECT.to_owned(),
            verifier: VERIFIER.to_owned(),
            resource: RESOURCE.to_owned(),
        }
    }

    fn approve(flow: &mut Flow) -> String {
        flow.approve(pending(), parent(), Access::View, NOW)
            .unwrap()
    }

    #[test]
    fn a_pending_request_works_once_and_expires() {
        let mut flow = Flow::default();
        let mut request = pending();
        request.expires_at = NOW + PENDING_TTL;
        let id = flow.begin(request.clone(), NOW).unwrap();
        assert!(flow.take("other", NOW).is_none());
        assert!(flow.take(&id, NOW).is_some());
        assert!(flow.take(&id, NOW).is_none(), "single use");
        let id = flow.begin(request, NOW).unwrap();
        assert!(flow.take(&id, NOW + PENDING_TTL).is_none(), "expired");
    }

    #[test]
    fn a_code_is_bound_to_client_redirect_challenge_and_resource() {
        let wrong: [fn(&mut Redemption); 6] = [
            |r| r.caller = Caller::Public("https://other.example/c".to_owned()),
            |r| r.redirect_uri.push('x'),
            |r| r.resource.push('x'),
            |r| r.verifier.push('x'),
            |r| r.verifier = "short".to_owned(),
            |r| r.verifier = CHALLENGE.to_owned(),
        ];
        for change in wrong {
            let mut flow = Flow::default();
            let code = approve(&mut flow);
            let mut request = redemption(&code);
            change(&mut request);
            assert!(flow.redeem(&request, NOW).is_none());
            // A failed attempt spends the code too.
            assert!(flow.redeem(&redemption(&code), NOW).is_none());
        }
        let mut flow = Flow::default();
        let code = approve(&mut flow);
        assert!(flow.redeem(&redemption(&code), NOW).is_some());
        assert!(flow.redeem(&redemption(&code), NOW).is_none());
    }

    #[test]
    fn a_code_lasts_60_seconds() {
        let mut flow = Flow::default();
        let code = approve(&mut flow);
        assert!(flow.redeem(&redemption(&code), NOW + CODE_TTL).is_none());
        let code = approve(&mut flow);
        let last = NOW + CODE_TTL.mul_f64(0.999);
        assert!(flow.redeem(&redemption(&code), last).is_some());
    }

    #[test]
    fn both_tables_are_bounded_and_refuse_when_full() {
        let mut flow = Flow::default();
        let mut request = pending();
        request.expires_at = NOW + PENDING_TTL;
        let first = flow.begin(request.clone(), NOW).unwrap();
        for _ in 1..MAX_PENDING {
            flow.begin(request.clone(), NOW).unwrap();
        }
        assert_eq!(flow.begin(request.clone(), NOW), Err(OAuthError::Full));
        assert!(flow.take(&first, NOW).is_some(), "nothing evicted");
        // Expired ones make room.
        let later = NOW + PENDING_TTL;
        assert!(flow.begin(request, later).is_ok());
        assert_eq!(flow.pending.len(), 1);

        for _ in 0..MAX_CODES {
            approve(&mut flow);
        }
        let full = flow.approve(pending(), parent(), Access::View, NOW);
        assert_eq!(full, Err(OAuthError::Full));
        assert_eq!(flow.outstanding(NOW + CODE_TTL), 0);
    }

    #[test]
    fn only_s256_shaped_challenges_are_valid() {
        assert!(valid_challenge(CHALLENGE));
        for bad in ["", "short", VERIFIER.trim_end_matches('k'), "a=b"] {
            assert!(!valid_challenge(bad), "{bad}");
        }
    }
}
