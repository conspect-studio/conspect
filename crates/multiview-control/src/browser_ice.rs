//! Startup-only browser TURN REST credentials; independent of native TURN.

use crate::limits::{Decision, Rate, RateLimiter};
use base64::Engine;
use hmac::{KeyInit, Mac};
use serde::Serialize;
use std::time::Instant;

/// Browser-compatible ICE server with an ephemeral TURN REST password.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IceServer {
    /// Operator-allowlisted TURN URLs.
    pub urls: Vec<String>,
    /// Expiry-prefixed TURN REST identity.
    pub username: String,
    /// HMAC credential, never the shared key.
    pub credential: String,
}

/// Obtain before constructing `RTCPeerConnection`. Never cache this response.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IceConfig {
    /// Empty explicitly means host-only ICE.
    #[serde(rename = "iceServers")]
    pub ice_servers: Vec<IceServer>,
    /// RFC3339 credential expiry (also the refresh deadline for host-only mode).
    pub expires_at: String,
    /// Fixed, bounded credential lifetime in seconds.
    pub ttl_seconds: u32,
}

enum Configuration {
    HostOnly,
    Relay { urls: Vec<String>, secret: String },
    Unavailable,
}

/// Immutable startup configuration. Deliberately neither Debug nor Serialize.
pub struct BrowserIce {
    configuration: Configuration,
    per_principal: RateLimiter,
    per_source: RateLimiter,
    started: Instant,
    #[cfg(test)]
    pub(crate) calls: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) admissions: std::sync::atomic::AtomicUsize,
}

impl BrowserIce {
    /// Resolve injected environment values once at startup. Both absent disables
    /// relay; partial, non-Unicode, empty or invalid configuration fails closed.
    #[must_use]
    pub fn from_environment() -> Self {
        let value = |name| match std::env::var(name) {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => Some(String::new()),
        };
        Self::from_values(
            value("MULTIVIEW_BROWSER_TURN_URLS"),
            value("MULTIVIEW_BROWSER_TURN_SECRET"),
        )
    }

    /// Construct from startup values, or injected fixtures. URLs are a comma
    /// separated operator allowlist (at most eight); no request can supply URLs.
    pub fn from_values(urls: Option<String>, secret: Option<String>) -> Self {
        let configuration = match (urls, secret) {
            (None, None) => Configuration::HostOnly,
            (Some(urls), Some(secret))
                if !secret.trim().is_empty()
                    && !secret.trim_start().starts_with("op://")
                    && secret.len() <= 4096
                    && urls.len() <= 4096 =>
            {
                let urls: Vec<String> = urls.split(',').map(str::to_owned).collect();
                if urls.len() <= 8 && urls.iter().all(|url| valid_url(url)) {
                    Configuration::Relay { urls, secret }
                } else {
                    Configuration::Unavailable
                }
            }
            _ => Configuration::Unavailable,
        };
        Self {
            configuration,
            per_principal: RateLimiter::new(
                4096,
                Rate {
                    capacity: 20,
                    refill_per_sec: 2,
                },
            ),
            per_source: RateLimiter::new(
                4096,
                Rate {
                    capacity: 5,
                    refill_per_sec: 1,
                },
            ),
            started: Instant::now(),
            #[cfg(test)]
            calls: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            admissions: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(crate) fn admit(&self, principal: &str, source: &str) -> bool {
        #[cfg(test)]
        self.admissions
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.admit_at(
            principal,
            source,
            u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        )
    }
    fn admit_at(&self, principal: &str, source: &str, now: u64) -> bool {
        self.per_principal.check(principal, now) == Decision::Allowed
            && self.per_source.check(&(principal, source), now) == Decision::Allowed
    }

    pub(crate) fn config_at(&self, principal: &str, now: u64) -> Result<IceConfig, ()> {
        #[cfg(test)]
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let expiry = now.checked_add(300).ok_or(())?;
        let expires_at =
            chrono::DateTime::from_timestamp(i64::try_from(expiry).map_err(|_| ())?, 0)
                .ok_or(())?
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let ice_servers = match &self.configuration {
            Configuration::HostOnly => Vec::new(),
            Configuration::Unavailable => return Err(()),
            Configuration::Relay { urls, secret } => {
                // Domain-separated, fixed-length pseudonym: no raw key id or token.
                let mut identity = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes())
                    .map_err(|_| ())?;
                identity.update(b"browser-turn-principal\0");
                identity.update(principal.as_bytes());
                let suffix = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(identity.finalize().into_bytes());
                let username = format!("{expiry}:{suffix}");
                let mut mac =
                    hmac::Hmac::<sha1::Sha1>::new_from_slice(secret.as_bytes()).map_err(|_| ())?;
                mac.update(username.as_bytes());
                let credential =
                    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
                vec![IceServer {
                    urls: urls.clone(),
                    username,
                    credential,
                }]
            }
        };
        Ok(IceConfig {
            ice_servers,
            expires_at,
            ttl_seconds: 300,
        })
    }
}

fn valid_url(url: &str) -> bool {
    let Some(host) = url
        .strip_prefix("turns:")
        .and_then(|rest| rest.strip_suffix(":443?transport=tcp"))
    else {
        return false;
    };
    // DNS only; dual-stack addresses belong in DNS, not ICE URL literals.
    // Also exclude numeric final labels interpreted as IPv4 by browser URL
    // parsers (including abbreviated, octal and hexadecimal forms).
    let last = host.rsplit('.').next().unwrap_or_default();
    if last.bytes().all(|b| b.is_ascii_digit())
        || last
            .strip_prefix("0x")
            .or_else(|| last.strip_prefix("0X"))
            .is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return false;
    }
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_credentials_and_expiry() {
        let provider = BrowserIce::from_values(
            Some("turns:relay.example:443?transport=tcp".into()),
            Some("fixture-secret".into()),
        );
        let value = provider.config_at("principal-a", 1_700_000_000).unwrap();
        let same = provider.config_at("principal-a", 1_700_000_001).unwrap();
        let other = provider.config_at("principal-b", 1_700_000_000).unwrap();
        assert_eq!(
            value.ice_servers[0].username.split_once(':').unwrap().1,
            same.ice_servers[0].username.split_once(':').unwrap().1
        );
        assert_ne!(value.ice_servers[0].username, other.ice_servers[0].username);
        assert!(!serde_json::to_string(&value)
            .unwrap()
            .contains("principal-a"));
        assert_eq!(value.ttl_seconds, 300);
        assert_eq!(value.expires_at, "2023-11-14T22:18:20Z");
        assert_eq!(
            value.ice_servers[0].username,
            "1700000300:EdILbyyjz46hheBPyMsLY4158pLTrjuCc0KkRXG3hhU"
        );
        assert_eq!(
            value.ice_servers[0].credential,
            "yiyy1IEsgtCyZ9OhHSwqXa9gP10="
        );
        assert!(!serde_json::to_string(&value)
            .unwrap()
            .contains("fixture-secret"));
    }

    #[test]
    fn empty_and_invalid_fail_closed() {
        assert!(BrowserIce::from_values(None, None)
            .config_at("principal-a", 0)
            .unwrap()
            .ice_servers
            .is_empty());
        for url in [
            "",
            "turn:relay.example:443?transport=tcp",
            "turn:relay.example:3478?transport=udp",
            "turn:[::1]:3478?transport=tcp",
            "turns:relay.example:443",
            "turns:relay.example:443?transport=udp",
            "turns:relay.example:444?transport=tcp",
            "turns:127.0.0.1:443?transport=tcp",
            "turns:0x7f000001:443?transport=tcp",
            "turns:127.0X1:443?transport=tcp",
            "turns:[::1]:443?transport=tcp",
            "turns:user@relay.example:443?transport=tcp",
            "turns:relay.example:443?transport=tcp\n",
            "turns://relay.example:443",
            "turns:user@relay.example:443",
            "turns:relay.example:443?transport=tcp&x=y",
            "turns:relay.example:0",
            "https:relay.example:443",
            "turns:relay.example:443/path",
            "turns:relay.example:443#x",
        ] {
            assert!(
                BrowserIce::from_values(Some(url.into()), Some("secret".into()))
                    .config_at("principal-a", 0)
                    .is_err(),
                "{url}"
            );
        }
        assert!(
            BrowserIce::from_values(Some("turn:relay.example:3478".into()), None)
                .config_at("principal-a", 0)
                .is_err()
        );
        assert!(BrowserIce::from_values(
            Some("turns:relay.example:443?transport=tcp".into()),
            Some("op://vault/item/field".into())
        )
        .config_at("principal-a", 0)
        .is_err());
        for secret in ["   ", "\t\n", " op://vault/item/field"] {
            assert!(BrowserIce::from_values(
                Some("turns:relay.example:443?transport=tcp".into()),
                Some(secret.into())
            )
            .config_at("principal-a", 0)
            .is_err());
        }
        assert!(BrowserIce::from_values(None, Some("secret".into()))
            .config_at("principal-a", 0)
            .is_err());
    }

    #[test]
    fn supported_urls_and_bounded_rate() {
        for url in [
            "turns:relay.example:443?transport=tcp",
            "turns:dual-stack.example:443?transport=tcp",
        ] {
            assert!(valid_url(url), "{url}");
        }
        let provider = BrowserIce::from_values(None, None);
        for _ in 0..5 {
            assert!(provider.admit_at("principal", "input:a", 0));
        }
        assert!(!provider.admit_at("principal", "input:a", 0));
        assert!(provider.admit_at("principal", "input:a", 1_000_000_000));
        assert_eq!(provider.per_source.cell_count(), 4096);
        assert_eq!(provider.per_principal.cell_count(), 4096);
        assert!(provider.config_at("principal", u64::MAX).is_err());
        let across_sources = BrowserIce::from_values(None, None);
        for n in 0..20 {
            assert!(across_sources.admit_at("operator", &format!("input:{n}"), 0));
        }
        assert!(!across_sources.admit_at("operator", "program", 0));
        assert!(across_sources.admit_at("operator", "program", 500_000_000));
    }
}
