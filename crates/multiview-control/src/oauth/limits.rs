//! Per-IP limits on the OAuth endpoints, on the management plane's fixed-size
//! lock-free limiter.

use std::net::{IpAddr, Ipv6Addr};
use std::time::Duration;

use super::registered::AppId;
use crate::limits::{Decision, Rate, RateLimiter};

const CELLS: usize = 4096;

/// What is being limited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Limit {
    /// The authorization page, GET and POST.
    Authorize,
    /// The token and revocation endpoints.
    Token,
    /// Conspect keys tried on the page.
    Key,
    /// Token and revocation requests that did not authenticate.
    Secret,
}

/// One limiter whose clock runs `slower` times slower, for rates below the
/// limiter's floor of one request per second.
struct Slow {
    limiter: RateLimiter,
    slower: u32,
}

impl Slow {
    fn new(burst: u32, seconds_per_request: u32) -> Self {
        Self {
            limiter: RateLimiter::new(
                CELLS,
                Rate {
                    capacity: burst,
                    refill_per_sec: 1,
                },
            ),
            slower: seconds_per_request.max(1),
        }
    }

    fn check(&self, key: &impl std::hash::Hash, now: Duration) -> Option<Duration> {
        // `slower` is at least 1, so the division cannot panic.
        let now = u64::try_from((now / self.slower).as_nanos()).unwrap_or(u64::MAX);
        match self.limiter.check(key, now) {
            Decision::Allowed => None,
            Decision::Limited { retry_after } => Some(retry_after.saturating_mul(self.slower)),
        }
    }
}

pub(crate) struct IpLimits {
    authorize: Slow,
    token: Slow,
    key: Slow,
    secret: Slow,
    app_secret: Slow,
}

impl Default for IpLimits {
    fn default() -> Self {
        Self {
            // Each request may fetch a client document.
            authorize: Slow::new(20, 3),
            token: Slow::new(30, 1),
            // Guessing a key: 10 at once, then one every 30 s.
            key: Slow::new(10, 30),
            // Charged by failures only, after the secret was checked: a right
            // secret always passes, whatever others tried.
            secret: Slow::new(10, 30),
            app_secret: Slow::new(10, 30),
        }
    }
}

impl IpLimits {
    pub(crate) fn check(&self, limit: Limit, peer: IpAddr, now: Duration) -> Option<Duration> {
        let limiter = match limit {
            Limit::Authorize => &self.authorize,
            Limit::Token => &self.token,
            Limit::Key => &self.key,
            Limit::Secret => &self.secret,
        };
        limiter.check(&bucket(peer), now)
    }

    /// Charge one wrong secret to the registered app it was tried for.
    pub(crate) fn wrong_secret(&self, app: AppId, now: Duration) -> Option<Duration> {
        self.app_secret.check(&app, now)
    }
}

/// One subscriber: an IPv4 address, or an IPv6 /64 (one host owns all of it).
fn bucket(peer: IpAddr) -> IpAddr {
    match peer.to_canonical() {
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
        v4 @ IpAddr::V4(_) => v4,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn key_attempts_wait_the_reported_time() {
        let limits = IpLimits::default();
        let peer = "192.0.2.1".parse().unwrap();
        let start = Duration::from_secs(1000);
        for _ in 0..10 {
            assert_eq!(limits.check(Limit::Key, peer, start), None);
        }
        let wait = limits.check(Limit::Key, peer, start).unwrap();
        assert_eq!(wait.as_secs(), 30);
        assert!(limits.check(Limit::Key, peer, start + wait / 2).is_some());
        assert_eq!(limits.check(Limit::Key, peer, start + wait), None);
        // The other limits and other addresses are separate.
        assert_eq!(limits.check(Limit::Token, peer, start), None);
    }

    #[test]
    fn an_ipv6_host_cannot_rotate_within_its_prefix() {
        let a = bucket("2001:db8:1:2:3:4:5:6".parse().unwrap());
        assert_eq!(a, bucket("2001:db8:1:2:ffff::1".parse().unwrap()));
        assert_ne!(a, bucket("2001:db8:1:3::1".parse().unwrap()));
        assert_eq!(
            bucket("::ffff:192.0.2.1".parse().unwrap()),
            "192.0.2.1".parse::<IpAddr>().unwrap()
        );
    }
}
