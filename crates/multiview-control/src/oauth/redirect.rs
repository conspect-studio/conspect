//! Redirect URI rules, and the URL that carries the answer back to the app.

use url::{Host, Url};

/// Longest accepted URL (client id or redirect URI), bytes.
pub(crate) const MAX_URL: usize = 2048;

/// A redirect URI that matched the client's registered list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    requested: String,
    url: Url,
    local: bool,
}

/// Parse `text` as a URL that is already in its canonical spelling, so that
/// what was matched, what is shown and what the browser opens are the same.
/// Refuses userinfo, fragments and hosts that could alter a CSP.
pub(crate) fn strict_url(text: &str) -> Option<Url> {
    if text.len() > MAX_URL {
        return None;
    }
    let url = Url::parse(text).ok()?;
    // The parser adds only the "/" of an empty path.
    let canonical = url.as_str() == text
        || (url.path() == "/" && {
            let (origin, rest) = url
                .as_str()
                .split_at(url.origin().ascii_serialization().len());
            text.strip_prefix(origin) == rest.strip_prefix('/')
        });
    let host_ok = match url.host()? {
        Host::Domain(name) => {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        }
        Host::Ipv4(_) | Host::Ipv6(_) => true,
    };
    (canonical
        && host_ok
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

/// RFC 8252 loopback hosts.
fn is_loopback(url: &Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
}

/// A loopback URI's text without its port: everything else must match exactly.
fn without_port(text: &str) -> Option<(String, &str)> {
    let url = strict_url(text)?;
    let start = format!("{}://{}", url.scheme(), url.host_str()?);
    let rest = text.strip_prefix(&start)?;
    let rest = match rest.strip_prefix(':') {
        Some(rest) => rest.trim_start_matches(|c: char| c.is_ascii_digit()),
        None => rest,
    };
    Some((start, rest))
}

/// Longest redirect URI an administrator can register, bytes. Every app with
/// every redirect at this length still fits the size limit of a private file.
const MAX_REGISTERED: usize = 512;

/// Whether an administrator may register `uri`: HTTPS with a DNS name, or HTTP
/// to this computer.
pub(super) fn registrable(uri: &str) -> bool {
    uri.len() <= MAX_REGISTERED
        && strict_url(uri).is_some_and(|url| match url.scheme() {
            // Other names for this computer would miss its warning.
            "https" => matches!(url.host(), Some(Host::Domain(name))
                if !name.ends_with('.') && !name.ends_with(".localhost")),
            "http" => is_loopback(&url),
            _ => false,
        })
}

impl Redirect {
    /// Match the requested URI against the client's registered ones.
    ///
    /// Exact string match, except that an `http` loopback redirect may use any
    /// port (RFC 8252 section 7.3). Everything else must be HTTPS.
    #[must_use]
    pub fn matching(requested: &str, registered: &[String]) -> Option<Self> {
        let url = strict_url(requested)?;
        let local = is_loopback(&url);
        let allowed = match url.scheme() {
            "http" => local,
            // CSP cannot name an IPv6 literal, so the browser could not return
            // to one. `[::1]` has its own page.
            "https" => local || !matches!(url.host(), Some(Host::Ipv6(_))),
            _ => false,
        };
        let any_port = local && url.scheme() == "http";
        let matches = registered.iter().any(|entry| {
            entry == requested || (any_port && without_port(entry) == without_port(requested))
        });
        (allowed && matches).then(|| Self {
            requested: requested.to_owned(),
            url,
            local,
        })
    }

    /// The URI exactly as the client sent it.
    #[must_use]
    pub fn as_requested(&self) -> &str {
        &self.requested
    }

    /// The host shown to the operator.
    #[must_use]
    pub fn host(&self) -> &str {
        self.url.host_str().unwrap_or_default()
    }

    /// The explicit port, if any.
    #[must_use]
    pub fn port(&self) -> Option<u16> {
        self.url.port()
    }

    /// Whether the redirect stays on the operator's own machine.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        self.local
    }

    /// Whether the browser needs the hand-back page: CSP `form-action` cannot
    /// name an IPv6 literal, so it would block the redirect after the POST.
    #[must_use]
    pub fn needs_hand_back(&self) -> bool {
        matches!(self.url.host(), Some(Host::Ipv6(_)))
    }

    /// The origin, for `form-action`.
    #[must_use]
    pub fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }

    /// The URL that carries `answer` (and always `iss`, RFC 9207) back.
    #[must_use]
    pub fn answer(&self, answer: &[(&str, &str)], state: Option<&str>, issuer: &str) -> String {
        let mut url = self.url.clone();
        {
            let mut query = url.query_pairs_mut();
            query.extend_pairs(answer);
            if let Some(state) = state {
                query.append_pair("state", state);
            }
            query.append_pair("iss", issuer);
        }
        url.into()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn matching(requested: &str, registered: &[&str]) -> Option<Redirect> {
        let registered: Vec<_> = registered.iter().map(|s| (*s).to_owned()).collect();
        Redirect::matching(requested, &registered)
    }

    #[test]
    fn https_redirects_match_exactly() {
        let registered = ["https://app.example/cb?x=1"];
        assert!(matching("https://app.example/cb?x=1", &registered).is_some());
        for other in [
            "https://app.example/cb",
            "https://app.example/cb?x=2",
            "https://app.example:8443/cb?x=1",
            "https://app.example/cb/?x=1",
            "https://APP.example/cb?x=1",
            "https://evil.example/cb?x=1",
            "http://app.example/cb?x=1",
        ] {
            assert!(matching(other, &registered).is_none(), "{other}");
        }
    }

    #[test]
    fn only_http_loopback_may_vary_its_port() {
        for (requested, registered) in [
            (
                "http://localhost:53682/callback",
                "http://localhost/callback",
            ),
            ("http://127.0.0.1:1/cb", "http://127.0.0.1:9000/cb"),
            ("http://[::1]:53682/cb", "http://[::1]/cb"),
            (
                "http://localhost/callback",
                "http://localhost:3118/callback",
            ),
        ] {
            let redirect = matching(requested, &[registered]).unwrap();
            assert!(redirect.is_local());
            assert_eq!(redirect.as_requested(), requested);
        }
        for (requested, registered) in [
            ("http://localhost:1/other", "http://localhost/callback"),
            (
                "http://localhost:1/callback?a=b",
                "http://localhost/callback",
            ),
            ("http://127.0.0.1:1/cb", "http://localhost/cb"),
            ("http://localhost:1", "http://localhost/"),
            ("https://localhost:2/cb", "https://localhost:1/cb"),
            ("https://app.example:2/cb", "https://app.example/cb"),
        ] {
            assert!(matching(requested, &[registered]).is_none(), "{requested}");
        }
    }

    #[test]
    fn unsafe_redirects_are_refused_even_when_registered() {
        for uri in [
            "http://app.example/cb",
            "http://192.168.1.4/cb",
            "http://localhost.evil.example/cb",
            "http://localhost./cb",
            "http://127.1/cb",
            "http://0.0.0.0/cb",
            "http://user@localhost/cb",
            "https://a:[PASSWORD]@app.example/cb",
            "https://app.example/cb#x",
            "https://[2001:db8::1]/cb",
            "https://a;script-src.example/cb",
            "https://*.example/cb",
            "https://app.example/a b",
            "https://app.example/a\nb",
            "https:\\\\app.example/cb",
            "cursor://callback/x",
            "javascript:alert(1)",
            "data:text/html,x",
            "/cb",
            "",
        ] {
            assert!(matching(uri, &[uri]).is_none(), "{uri:?}");
        }
        let long = format!("https://app.example/{}", "a".repeat(MAX_URL));
        assert!(matching(&long, &[&long]).is_none());
    }

    #[test]
    fn answers_keep_the_registered_query_and_the_state_verbatim() {
        let redirect = matching(
            "https://app.example/cb?x=1",
            &["https://app.example/cb?x=1"],
        );
        let state = "a b&c=d#\"<'%2B+é";
        let answer = redirect
            .unwrap()
            .answer(&[("code", "C")], Some(state), "https://me.example");
        let pairs: Vec<_> = Url::parse(&answer)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        let expected = [
            ("x", "1"),
            ("code", "C"),
            ("state", state),
            ("iss", "https://me.example"),
        ];
        assert_eq!(pairs, expected.map(|(k, v)| (k.to_owned(), v.to_owned())));
        assert!(!answer.contains(['"', '<', '\'', ' ', '#']), "{answer}");
    }

    #[test]
    fn an_empty_path_is_accepted_and_only_ipv6_needs_the_hand_back_page() {
        let https = matching("https://app.example", &["https://app.example"]).unwrap();
        assert!(!https.needs_hand_back() && !https.is_local());
        assert_eq!(https.origin(), "https://app.example");
        let v6 = matching("http://[::1]:5/cb", &["http://[::1]/cb"]).unwrap();
        assert!(v6.needs_hand_back());
        assert_eq!((v6.host(), v6.port()), ("[::1]", Some(5)));
        assert!(!matching("http://127.0.0.1:5/cb", &["http://127.0.0.1/cb"])
            .unwrap()
            .needs_hand_back());
    }
}
