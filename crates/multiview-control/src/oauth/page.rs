//! The HTML the operator sees. One render function over a typed view model:
//! no script, no external asset, and every value from outside is escaped.

use std::fmt::Write as _;
use std::time::Duration;

use super::table::Access;

/// The one inline style; its hash is in the content security policy.
pub(crate) const STYLE: &str = "body{font:1rem/1.5 system-ui,sans-serif;max-width:32rem;\
margin:2rem auto;padding:0 1rem;overflow-wrap:anywhere}";

/// Why the key was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// Empty, unknown or wrong.
    NotAccepted,
    /// The key can only view, and Operate was chosen. View only is now selected.
    ViewOnly,
}

/// The sign-in form.
#[derive(Debug, Clone)]
pub struct Connect {
    /// The single-use id of this request.
    pub request: String,
    /// Host of the app's verified web address.
    pub app_host: String,
    /// The name the app claims. Anyone can claim any name.
    pub claimed_name: String,
    /// Host the browser returns to.
    pub return_host: String,
    /// Port on this computer, when `local`.
    pub port: Option<u16>,
    /// The browser returns to a program on the operator's own computer.
    pub local: bool,
    /// The return host is not the app's host.
    pub hosts_differ: bool,
    /// The selected access.
    pub access: Access,
    /// What was wrong with the last key.
    pub error: Option<KeyError>,
    /// Longest connection.
    pub absolute: Duration,
    /// Longest unused connection.
    pub idle: Duration,
}

/// Everything the page can show.
#[derive(Debug, Clone)]
pub enum View {
    /// The form.
    Connect(Box<Connect>),
    /// The request is unknown, used or too old.
    Expired,
    /// The app or its return address could not be verified.
    Unverified,
    /// The app was verified but asked for something this server refuses. The
    /// operator goes back by choice: an automatic redirect here would let any
    /// site use this server as an open redirect.
    NotUsable {
        /// Host the link goes to.
        return_host: String,
        /// The validated address, with the error.
        url: String,
    },
    /// The submission was malformed or came from another site.
    Refused,
    /// Too many attempts; the real time to wait.
    TooMany {
        /// How long to wait.
        wait: Duration,
    },
    /// Return to a program at `[::1]`: the exact address.
    HandBack {
        /// The address, with the answer.
        url: String,
    },
}

/// Escape text for HTML content and double-quoted attributes.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// "45 seconds", "5 minutes": rounded up, so it is never too short.
fn wait_text(wait: Duration) -> String {
    let seconds = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() > 0))
        .max(1);
    let (count, unit) = if seconds <= 60 {
        (seconds, "second")
    } else {
        (seconds.div_ceil(60), "minute")
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

fn days(duration: Duration) -> u64 {
    duration.as_secs() / (24 * 60 * 60)
}

/// Render the page for `server_host`.
#[must_use]
pub fn render(server_host: &str, view: &View) -> String {
    let server = escape(server_host);
    let (title, head, body) = match view {
        View::Connect(connect) => connect_page(connect),
        View::Expired => message(
            "This request has expired",
            "Nothing was connected. Start again from the app.",
        ),
        View::Unverified => message(
            "Conspect could not verify this app",
            "Nothing was connected and nothing was sent to the app. Start again from the app. \
             If this happens again, ask your administrator. The app may not work with Conspect.",
        ),
        View::NotUsable { return_host, url } => (
            "This request cannot be used".to_owned(),
            String::new(),
            format!(
                "<h1>This request cannot be used</h1>\n<p>Nothing was connected. The app asked \
                 for something this server does not accept, or the server cannot accept a new app \
                 now.</p>\n<p>This link goes to <strong>{host}</strong>. Use it only if you just \
                 started this yourself.</p>\n<p><a href=\"{url}\">Go back to {host}</a></p>\n",
                host = escape(return_host),
                url = escape(url),
            ),
        ),
        View::Refused => message(
            "This request was not accepted",
            "Nothing was connected. Start again from the app.",
        ),
        View::TooMany { wait } => message(
            "Too many attempts",
            &format!(
                "Nothing was connected. Wait {}, then start again from the app.",
                wait_text(*wait)
            ),
        ),
        View::HandBack { url } => {
            let url = escape(url);
            (
                "Returning to the app".to_owned(),
                format!("<meta http-equiv=\"refresh\" content=\"0;url={url}\">\n"),
                format!(
                    "<h1>Returning to the app</h1>\n<p>If nothing happens, use the link below.</p>\n\
                     <p><a href=\"{url}\">Return to the app on this computer</a></p>\n\
                     <p>If the link does not work, start again from the app.</p>\n"
                ),
            )
        }
    };
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n{head}\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title} – Conspect</title>\n<style>{STYLE}</style>\n</head>\n<body>\n<main>\n\
         <p>Conspect<br>Server: {server}</p>\n{body}</main>\n</body>\n</html>\n"
    )
}

fn message(title: &str, text: &str) -> (String, String, String) {
    (
        title.to_owned(),
        String::new(),
        format!("<h1>{title}</h1>\n<p>{text}</p>\n"),
    )
}

fn connect_page(view: &Connect) -> (String, String, String) {
    let app = escape(&view.app_host);
    let name = escape(&view.claimed_name);
    let back = escape(&view.return_host);
    let mut body = String::from("<h1>Connect an app to this server</h1>\n");
    if view.local {
        let port = view
            .port
            .map_or_else(String::new, |port| format!(", port {port}"));
        let _ = write!(
            body,
            "<p>After this, you go back to<br><strong>This computer</strong><br>{back}{port}</p>\n\
             <p>The app says it is from<br><strong>{app}</strong></p>\n"
        );
    } else {
        let _ = write!(
            body,
            "<p>App web address<br><strong>{app}</strong></p>\n\
             <p>After this, you go back to<br><strong>{back}</strong></p>\n"
        );
    }
    let _ = write!(
        body,
        "<p>The app calls itself “<bdi>{name}</bdi>”. Any app can use any name.</p>\n"
    );
    if view.local {
        let _ = write!(
            body,
            "<p><strong>This goes to an app on this computer.</strong> \
             Any program on this computer can claim to be {app}.</p>\n"
        );
    }
    if view.hosts_differ {
        body.push_str(
            "<p><strong>The address you go back to is different from the app web address.</strong> \
             If you do not recognise both addresses, choose Cancel.</p>\n",
        );
    }
    let error = match view.error {
        None => "",
        Some(KeyError::NotAccepted) => "That key was not accepted. Check it and try again.",
        Some(KeyError::ViewOnly) => {
            "That key can only view, so View only is now selected. Paste the key again to \
             connect, or use a key that can operate."
        }
    };
    let (error, invalid, described) = if error.is_empty() {
        (String::new(), "", "")
    } else {
        (
            format!("<p id=\"key-error\" role=\"alert\"><strong>{error}</strong></p>\n"),
            " aria-invalid=\"true\" autofocus",
            "key-error ",
        )
    };
    let (view_only, operate) = match view.access {
        Access::View => (" checked", ""),
        Access::Operate => ("", " checked"),
    };
    let request = escape(&view.request);
    let (absolute, idle) = (days(view.absolute), days(view.idle));
    let _ = write!(
        body,
        "<form method=\"post\" action=\"/oauth/authorize\">\n\
         <input type=\"hidden\" name=\"request\" value=\"{request}\">\n\
         <p>Connect only if you just started this yourself. If someone sent you this link, \
         choose Cancel.</p>\n\
         <p><label for=\"key\">Conspect key</label></p>\n\
         <p id=\"key-hint\">The app never receives your key. The app can never do more than this \
         key allows.</p>\n{error}\
         <p><input type=\"password\" id=\"key\" name=\"key\" required \
         autocomplete=\"current-password\" spellcheck=\"false\" \
         aria-describedby=\"{described}key-hint\"{invalid}></p>\n\
         <fieldset>\n<legend>What the app can do</legend>\n\
         <p><label><input type=\"radio\" name=\"access\" value=\"view\"{view_only}> \
         <strong>View only</strong></label><br>See sources, layouts, outputs, players and their \
         status. It cannot change anything.</p>\n\
         <p><label><input type=\"radio\" name=\"access\" value=\"operate\"{operate}> \
         <strong>Operate</strong></label><br><strong>Can change what is on air.</strong> The app \
         can start and stop sources, control players, change what outputs show and switch what \
         is on air.</p>\n</fieldset>\n\
         <p>The app stays connected for up to {absolute} days. If it is not used for {idle} days, \
         it is disconnected sooner. An administrator can disconnect it in Settings.</p>\n\
         <p><button type=\"submit\" name=\"action\" value=\"connect\">Connect</button>\n\
         <button type=\"submit\" name=\"action\" value=\"cancel\" formnovalidate>Cancel</button>\
         </p>\n</form>\n"
    );
    let title = if view.error.is_some() {
        "Error: Connect an app"
    } else {
        "Connect an app"
    };
    (
        title.to_owned(),
        // The response header stays `no-referrer`; under it a browser would
        // send `Origin: null` with this form, which the POST refuses.
        "<meta name=\"referrer\" content=\"same-origin\">\n".to_owned(),
        body,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connect() -> Connect {
        Connect {
            request: "id".to_owned(),
            app_host: "app.example".to_owned(),
            claimed_name: "App".to_owned(),
            return_host: "app.example".to_owned(),
            port: None,
            local: false,
            hosts_differ: false,
            access: Access::View,
            error: None,
            absolute: Duration::from_secs(super::super::table::ABSOLUTE_TTL),
            idle: Duration::from_secs(super::super::table::IDLE_TTL),
        }
    }

    fn page(view: Connect) -> String {
        render("me.example", &View::Connect(Box::new(view)))
    }

    #[test]
    fn the_form_page_carries_the_referrer_meta_and_no_script() {
        let html = page(connect());
        assert!(html.contains("<meta name=\"referrer\" content=\"same-origin\">"));
        assert!(!html.contains("<script") && !html.contains("http"));
        assert!(html.contains("up to 90 days") && html.contains("not used for 30 days"));
        assert!(html.contains("value=\"view\" checked") && !html.contains("role=\"alert\""));
        for other in [View::Expired, View::Unverified, View::Refused] {
            let html = render("me.example", &other);
            assert!(!html.contains("referrer") && !html.contains("<form"));
        }
    }

    #[test]
    fn everything_from_the_client_is_escaped() {
        let hostile = "\"><script>alert('1')</script>&amp;";
        let html = page(Connect {
            claimed_name: hostile.to_owned(),
            app_host: hostile.to_owned(),
            return_host: hostile.to_owned(),
            local: true,
            ..connect()
        });
        assert!(!html.contains("<script") && !html.contains(hostile));
        let html = render(
            hostile,
            &View::HandBack {
                url: hostile.to_owned(),
            },
        );
        assert!(!html.contains("<script") && !html.contains(hostile));
    }

    #[test]
    fn an_unusable_request_offers_one_escaped_link_and_no_refresh() {
        let html = render(
            "me.example",
            &View::NotUsable {
                return_host: "<b>.example".to_owned(),
                url: "https://app.example/?a=1&b=\"<x>".to_owned(),
            },
        );
        assert!(!html.contains("http-equiv") && !html.contains("<form"));
        assert_eq!(html.matches("href=").count(), 1);
        assert!(html.contains("href=\"https://app.example/?a=1&amp;b=&quot;&lt;x&gt;\""));
        assert!(html.contains("&lt;b&gt;.example"));
    }

    #[test]
    fn local_and_different_hosts_are_warned_about() {
        let html = page(Connect {
            local: true,
            port: Some(53682),
            return_host: "[::1]".to_owned(),
            ..connect()
        });
        assert!(html.contains("This goes to an app on this computer"));
        assert!(html.contains("[::1], port 53682"));
        let html = page(Connect {
            hosts_differ: true,
            ..connect()
        });
        assert!(html.contains("different from the app web address"));
    }

    #[test]
    fn waits_are_rounded_up() {
        for (millis, text) in [
            (1, "1 second"),
            (29_001, "30 seconds"),
            (60_000, "60 seconds"),
            (61_000, "2 minutes"),
            (300_000, "5 minutes"),
        ] {
            assert_eq!(wait_text(Duration::from_millis(millis)), text);
        }
    }
}
