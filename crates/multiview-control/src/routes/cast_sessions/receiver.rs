//! Find a Cast receiver by its stable id (the `id` TXT record), not by an
//! address another display can hold by now.
//!
//! mDNS answers are unauthenticated: an id is a hint that keeps an operator's
//! choice on one display, not proof of its owner. Every doubt is a refusal: two
//! displays with one id, two displays on one endpoint, a display the caller may
//! not see. Nothing here adopts a device or matches a display name.
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use multiview_config::device::net_guard::{self, DialPolicy};

use super::{screen_cast_dial_target, Action, AppState, Principal, StartCastSessionRequest};
use crate::cast_streams::AuthOrigin;
use crate::devices::cast::session::{ReceiverBinding, ReceiverEndpoint, ReceiverResolver};
use crate::devices::discovery::{DiscoveredService, DiscoveryDriverKind};
use crate::error::{ControlError, ControlResult};
use crate::routes::cast_streams::model_requires_720p;
use crate::routes::discovery::{visible_discovery_rows, Scanner};

/// A start may use a row this recent without another scan: the operator just
/// picked it. A reconnect always scans.
const RECENT: Duration = Duration::from_secs(30);

/// A receiver found by id.
#[derive(Debug)]
pub(super) struct Target {
    pub(super) binding: ReceiverBinding,
    /// The model plays at most 1280 × 720.
    pub(super) limit_to_720p: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Found {
    endpoint: ReceiverEndpoint,
    limit_to_720p: bool,
    recent: bool,
}

/// Why no receiver was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Miss {
    Absent,
    Ambiguous,
    Unreachable,
}

impl From<Miss> for ControlError {
    fn from(miss: Miss) -> Self {
        Self::Conflict(
            match miss {
                Miss::Absent => {
                    "The display was not found on the network. Check that it is on, then try again."
                }
                Miss::Ambiguous => {
                    "More than one display claims this identity or address. Nothing was started."
                }
                Miss::Unreachable => {
                    "The display has no address that this engine is allowed to connect to."
                }
            }
            .into(),
        )
    }
}

/// The canonical form of a receiver id: 32 lower-case hexadecimal digits.
fn normalize(id: &str) -> Option<String> {
    let id = id.trim();
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_ascii_lowercase())
}

/// The one id a row advertises. Contradicting `id` records advertise none.
fn advertised_id(row: &DiscoveredService) -> Option<String> {
    let mut ids = row.ids().map(normalize);
    let first = ids.next()??;
    ids.all(|id| id.as_ref() == Some(&first)).then_some(first)
}

/// Endpoints this engine can and may dial, in advertised (IPv6-first) order.
/// A link-local address is useless without the interface it was seen on.
fn dialable(row: &DiscoveredService, policy: &DialPolicy) -> Vec<SocketAddr> {
    row.endpoints
        .iter()
        .filter_map(|e| e.address.parse::<SocketAddr>().ok())
        .filter(|a| match a.ip() {
            IpAddr::V6(ip) => !ip.is_unicast_link_local(),
            IpAddr::V4(ip) => !ip.is_link_local(),
        })
        .filter(|a| net_guard::screen_ip(a.ip(), policy).is_ok())
        .collect()
}

/// The one receiver with `id` among `rows` that `principal` may see.
fn find(
    rows: &[DiscoveredService],
    principal: &Principal,
    id: &str,
    policy: &DialPolicy,
) -> Result<Found, Miss> {
    let cast = |row: &&DiscoveredService| row.driver_kind == DiscoveryDriverKind::Cast;
    let visible = visible_discovery_rows(principal, rows.to_vec());
    let mut claims = visible
        .iter()
        .filter(cast)
        .filter(|row| advertised_id(row).as_deref() == Some(id));
    let row = claims.next().ok_or(Miss::Absent)?;
    if claims.next().is_some() {
        return Err(Miss::Ambiguous);
    }
    let addresses = dialable(row, policy);
    let shared = rows
        .iter()
        .filter(cast)
        .filter(|other| advertised_id(other).as_deref() != Some(id))
        .flat_map(|other| &other.endpoints)
        .filter_map(|e| e.address.parse::<SocketAddr>().ok())
        .any(|a| addresses.contains(&a));
    if shared {
        return Err(Miss::Ambiguous);
    }
    let first = addresses.first().ok_or(Miss::Unreachable)?;
    Ok(Found {
        endpoint: ReceiverEndpoint {
            address: first.to_string(),
            fallback: addresses
                .iter()
                .find(|a| first.is_ipv6() && a.is_ipv4())
                .map(ToString::to_string),
        },
        limit_to_720p: model_requires_720p(row),
        recent: row.seen_within(RECENT, Instant::now()),
    })
}

/// Resolve the request's display before any side effect. With a receiver id,
/// `request.address` becomes where that receiver is now. Without one the
/// address is screened as given and stays the only identity: `None`.
pub(super) async fn bind(
    state: &AppState,
    principal: &Principal,
    origin: AuthOrigin,
    request: &mut StartCastSessionRequest,
) -> ControlResult<Option<Target>> {
    let Some(id) = request.receiver_id.as_deref() else {
        screen_cast_dial_target(&request.address, &state.dial_policy).await?;
        return Ok(None);
    };
    let id = normalize(id).ok_or_else(|| {
        ControlError::Validation("receiver_id must be 32 hexadecimal digits".into())
    })?;
    let target = resolve(state, principal, origin, &id, false).await?;
    request.address.clone_from(&target.binding.endpoint.address);
    request.receiver_id = Some(id);
    Ok(Some(target))
}

/// Find receiver `id` for `principal`; `scan` skips the recent inventory.
pub(super) async fn resolve(
    state: &AppState,
    principal: &Principal,
    origin: AuthOrigin,
    id: &str,
    scan: bool,
) -> ControlResult<Target> {
    let scanner = Scanner::of(state);
    // The scan route's gate: who may not see this node's discovery may not
    // spend its scan budget either.
    scanner.authorize(principal)?;
    let policy = Arc::clone(&state.dial_policy);
    let recent = (!scan)
        .then(|| find(&scanner.inventory.snapshot(), principal, id, &policy).ok())
        .flatten()
        .filter(|found| found.recent);
    let found = if let Some(found) = recent {
        found
    } else {
        let rows = scanner.fresh_rows().await.ok_or(Miss::Absent)?;
        find(&rows, principal, id, &policy)?
    };
    let api_keys = Arc::clone(&state.api_keys);
    let (owner, id) = (principal.clone(), id.to_owned());
    let resolver: ReceiverResolver = Arc::new(move || {
        // As every live grant: a key's CURRENT scope decides, a removed key
        // finds nothing.
        let owner = match origin {
            AuthOrigin::ApiKey => api_keys
                .principal_for_key(&owner.key_id)
                .filter(|current| current.role.require(Action::Write).is_ok()),
            AuthOrigin::Jwt | AuthOrigin::LocalAdmin => Some(owner.clone()),
            AuthOrigin::ConnectedApp => None,
        };
        let (scanner, policy, id) = (scanner.clone(), Arc::clone(&policy), id.clone());
        Box::pin(async move {
            let owner = owner?;
            // A key moved to another domain may not spend scans here.
            scanner.authorize(&owner).ok()?;
            let rows = scanner.fresh_rows().await?;
            find(&rows, &owner, &id, &policy)
                .ok()
                .map(|found| found.endpoint)
        })
    });
    Ok(Target {
        binding: ReceiverBinding {
            endpoint: found.endpoint,
            resolver,
        },
        limit_to_720p: found.limit_to_720p,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::auth::Role;
    use crate::devices::discovery::RawDiscoveredService;

    const A: &str = "0123456789abcdef0123456789abcdef";
    const B: &str = "fedcba9876543210fedcba9876543210";

    fn row(instance: &str, id: &str, port: u16, addresses: &[&str]) -> DiscoveredService {
        let raw = RawDiscoveredService::new(
            "_googlecast._tcp.local.",
            instance,
            "display.local.",
            port,
            addresses.iter().map(|a| a.parse().unwrap()).collect(),
            vec![
                ("id".into(), id.into()),
                ("fn".into(), "Lobby".into()),
                ("md".into(), "Google Nest Hub".into()),
            ],
        );
        DiscoveredService::from_raw(&raw, None, Instant::now(), Some("site-a".into()))
    }

    fn principal(domains: Option<&[&str]>) -> Principal {
        Principal {
            key_id: "k".into(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: domains.map(|d| d.iter().map(|s| (*s).into()).collect()),
        }
    }

    fn look(rows: &[DiscoveredService], id: &str) -> Result<Found, Miss> {
        find(rows, &principal(None), id, &DialPolicy::allow_lan())
    }

    #[test]
    fn ids_are_canonical_or_nothing() {
        assert_eq!(normalize(&A.to_uppercase()).as_deref(), Some(A));
        for bad in ["", "abc", "0123456789abcdef0123456789abcdeg", "Lobby"] {
            assert_eq!(normalize(bad), None, "{bad}");
        }
        let mut both = row("a", A, 8009, &["192.0.2.1"]);
        assert_eq!(advertised_id(&both).as_deref(), Some(A));
        let mut second = both.txt.iter().find(|t| t.key == "id").unwrap().clone();
        second.value = B.into();
        both.txt.push(second);
        assert_eq!(advertised_id(&both), None);
    }

    #[test]
    fn identity_decides_not_name_or_order_and_ipv4_is_only_a_fallback() {
        let rows = [
            row("b", B, 8009, &["2001:db8::1"]),
            row("a", A, 8010, &["192.0.2.2", "fe80::2", "2001:db8::2"]),
        ];
        let found = look(&rows, A).unwrap();
        assert_eq!(found.endpoint.address, "[2001:db8::2]:8010");
        assert_eq!(found.endpoint.fallback.as_deref(), Some("192.0.2.2:8010"));
        assert!(found.limit_to_720p);
        assert_eq!(look(&rows, B).unwrap().endpoint.fallback, None);
        let v4 = look(&[row("a", A, 8009, &["192.0.2.2", "192.0.2.3"])], A).unwrap();
        assert_eq!(v4.endpoint.address, "192.0.2.2:8009");
        assert_eq!(v4.endpoint.fallback, None);
    }

    #[test]
    fn every_doubt_is_a_refusal() {
        assert_eq!(look(&[], A), Err(Miss::Absent));
        let twice = [
            row("a", A, 8009, &["2001:db8::1"]),
            row("copy", A, 8009, &["2001:db8::2"]),
        ];
        assert_eq!(look(&twice, A), Err(Miss::Ambiguous));
        // One endpoint, two displays: the address was reused.
        let reused = [
            row("a", A, 8009, &["2001:db8::1", "192.0.2.1"]),
            row("b", B, 8009, &["192.0.2.1"]),
        ];
        assert_eq!(look(&reused, A), Err(Miss::Ambiguous));
        // A speaker group shares the host, not the port.
        let group = [
            row("a", A, 8009, &["2001:db8::1"]),
            row("group", B, 32001, &["2001:db8::1"]),
        ];
        assert!(look(&group, A).is_ok());
        let undialable = [row("a", A, 8009, &["fe80::1", "127.0.0.1"])];
        assert_eq!(look(&undialable, A), Err(Miss::Unreachable));
    }

    #[test]
    fn a_display_outside_the_callers_domain_is_absent() {
        let rows = [row("a", A, 8009, &["2001:db8::1"])];
        let policy = DialPolicy::allow_lan();
        let seen = |domains| find(&rows, &principal(Some(domains)), A, &policy);
        assert!(seen(&["site-a"]).is_ok());
        assert_eq!(seen(&["site-b"]), Err(Miss::Absent));
    }
}
