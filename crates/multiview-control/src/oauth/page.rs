//! The HTML the operator sees. One render function over a typed view model:
//! no script, no external asset, and every value from outside is escaped.

use std::fmt::Write as _;
use std::time::Duration;

use super::table::Access;

/// The one inline style; its hash is in the content security policy. The
/// colours are the web app's tokens (`web/src/index.css`); `--control`,
/// `--focus` and `--warn` differ for contrast.
pub(crate) const STYLE: &str = r#"
:root{color-scheme:light dark;--bg:oklch(1 0 0);--fg:oklch(.145 0 0);--card:oklch(1 0 0);--primary:oklch(.205 0 0);--on-primary:oklch(.985 0 0);--muted:oklch(.5 0 0);--danger:oklch(.54 .22 27.3);--border:oklch(.922 0 0);--control:oklch(.6 0 0);--focus:oklch(.45 0 0);--warn:oklch(.62 .13 75)}
@media (prefers-color-scheme:dark){:root{--bg:oklch(.145 0 0);--fg:oklch(.985 0 0);--card:oklch(.205 0 0);--primary:oklch(.985 0 0);--on-primary:oklch(.205 0 0);--muted:oklch(.708 0 0);--danger:oklch(.704 .191 22.2);--border:oklch(1 0 0/12%);--control:oklch(.6 0 0);--focus:oklch(.8 0 0);--warn:oklch(.82 .15 85)}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--fg);font-family:system-ui,-apple-system,"Segoe UI",Roboto,sans-serif;font-size:.875rem;line-height:1.5;-webkit-font-smoothing:antialiased;overflow-wrap:anywhere}
:focus-visible{outline:3px solid var(--focus);outline-offset:2px}
h1,p{margin:0}
h1{text-wrap:balance}
.muted{color:var(--muted)}
.card{background:var(--card);border:1px solid var(--border);border-radius:14px;box-shadow:0 1px 3px rgb(0 0 0/.08)}
.btn{display:inline-flex;align-items:center;justify-content:center;gap:8px;min-height:44px;min-width:44px;padding:8px 20px;border-radius:8px;font-family:inherit;font-size:.875rem;font-weight:500;line-height:1.2;text-align:center;border:1px solid var(--control);background:var(--bg);color:var(--fg);cursor:pointer;overflow-wrap:normal}
.btn.primary{background:var(--primary);border-color:var(--primary);color:var(--on-primary)}
.error{color:var(--danger);font-weight:600}
main{width:100%;max-width:28rem;min-height:100dvh;margin:0 auto;padding:16px;display:flex;flex-direction:column;justify-content:center}
@media(min-width:640px){main{padding:32px 16px}}
.card{padding:24px}@media(max-width:479px){.card{padding:20px 16px}}
.brand{font-weight:600;font-size:1.125rem;letter-spacing:-.01em}
h1{font-size:1.25rem;line-height:1.3;margin:20px 0 16px}
.app{border:1px solid var(--border);border-radius:10px;padding:14px}
.label{font-size:.75rem;color:var(--muted)}
.app{container-type:inline-size}
.host{font-size:1.375rem;font-weight:700;line-height:1.3}
@container (max-width:20rem){.host{font-size:1.125rem}}
@container (max-width:11rem){.host{font-size:1rem}.back{font-size:.875rem}}
.back{font-size:1rem;font-weight:600}
.app hr{border:0;border-top:1px solid var(--border);margin:12px 0}
.note{border:1px solid var(--warn);border-radius:8px;padding:10px 12px;margin-top:12px}
.note strong{display:block}
form{margin:20px 0 0}
.consent{margin-bottom:16px}
label.field,legend{display:block;font-weight:600;margin-bottom:4px;padding:0}
input[type=password]{width:100%;min-height:44px;margin-top:6px;border:1px solid var(--control);border-radius:8px;background:transparent;color:var(--fg);padding:8px 12px;font-family:inherit;font-size:1rem}
input[aria-invalid=true]{border:2px solid var(--danger);margin:10px 0}
.under{margin-top:6px}
.nw{white-space:nowrap}
@container (max-width:18em){.nwh{white-space:normal}}
input[aria-invalid=true]:focus-visible{outline-color:var(--danger)}
.error{margin:8px 0 0}.error.below{margin:6px 0 0}
fieldset{border:0;padding:0;margin:20px 0 0;min-width:0}
.choice{display:flex;gap:12px;align-items:flex-start;border:1px solid var(--control);border-radius:10px;padding:12px;margin-top:8px;min-height:44px;cursor:pointer}
.choice:has(input:checked){border-width:2px;padding:11px;border-color:var(--fg)}
.choice input{appearance:none;width:20px;height:20px;margin:1px 0 0;flex:none;border:2px solid var(--control);border-radius:50%;background:transparent}
.choice input:checked{border-color:var(--fg);background:radial-gradient(circle,var(--fg) 0 45%,transparent 50%)}
@media (forced-colors:active){.choice input{appearance:auto}}
.choice>span{min-width:0}
.choice b,.choice strong{display:block}
.choice strong{color:var(--fg)}
.wi{color:var(--warn);font-size:1.25em;line-height:1}
.lasts{margin-top:20px}
.link{display:inline-flex;align-items:center;min-height:44px;min-width:44px;margin-top:12px;color:var(--fg);text-decoration:underline;text-underline-offset:4px;font-weight:600}
.actions{display:flex;flex-direction:column;gap:8px;margin-top:16px}
.after{margin-top:12px}
.returning{margin-top:16px}
@media(max-width:359px){main{padding:8px}.card{padding:16px 10px}.app{padding:10px 8px}}
@media(min-width:480px){.actions{flex-direction:row}.actions .btn{flex:1}}
"#;

/// The mark before a warning; screen readers get the words alone.
const WARNING: &str = "<span aria-hidden=\"true\">⚠ </span>";

/// The shared page that forwards to the Home Assistant saved in a browser.
const MY_HOME_ASSISTANT_HOST: &str = "my.home-assistant.io";

/// Why the key was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// Empty, unknown or wrong.
    NotAccepted,
    /// Text without a dot, so not a whole key: often the client secret of a
    /// registered app. Other apps are told it was not accepted.
    Incomplete,
    /// The key can only view, and Operate was chosen. View only is now selected.
    ViewOnly,
}

/// What is known about the app that asks.
#[derive(Debug, Clone)]
pub enum AppIdentity {
    /// From its metadata document.
    Verified {
        /// Host of the app's verified web address.
        host: String,
        /// The name the app claims. Anyone can claim any name.
        claimed_name: String,
        /// The return host is not that host.
        hosts_differ: bool,
    },
    /// Added by an administrator (#1139). Nothing about it was verified.
    Registered {
        /// The name the administrator typed.
        name: String,
    },
}

/// The sign-in form.
#[derive(Debug, Clone)]
pub struct Connect {
    /// The single-use id of this request.
    pub request: String,
    /// Who asks.
    pub app: AppIdentity,
    /// Host the browser returns to.
    pub return_host: String,
    /// Port on this computer, when `local`.
    pub port: Option<u16>,
    /// The browser returns to a program on the operator's own computer.
    pub local: bool,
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
        /// The cause is this server (full, or an error), not the request.
        server_side: bool,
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

/// A host, escaped, that may wrap after a dot but keeps its last label.
fn wrapping_host(host: &str) -> String {
    let host = escape(host);
    match host.rsplit_once('.') {
        Some((head, last)) => format!("{}.{last}", head.replace('.', ".<wbr>")),
        None => host,
    }
}

/// Title, extra head elements and card content of one view.
type Parts = (String, String, String);

/// Render the page for `server_host`.
#[must_use]
pub fn render(server_host: &str, view: &View) -> String {
    let server = escape(server_host);
    let (title, head, body) = match view {
        View::Connect(connect) => connect_page(connect),
        View::Expired => failure(
            "This request has expired",
            "Nothing was connected. Start again from the app.",
        ),
        View::Unverified => failure(
            "Conspect could not verify this app",
            "Nothing was connected and nothing was sent to the app. Start again from the app. \
             If this happens again, ask your administrator. The app may not work with Conspect.",
        ),
        View::NotUsable {
            return_host,
            url,
            server_side,
        } => not_usable_page(return_host, url, *server_side),
        View::Refused => failure(
            "This request was not accepted",
            "Nothing was connected. Start again from the app. If this happens again, ask your \
             administrator.",
        ),
        View::TooMany { wait } => failure(
            "Too many attempts",
            &format!(
                "Nothing was connected. Wait {}, then start again from the app.",
                wait_text(*wait)
            ),
        ),
        View::HandBack { url } => hand_back_page(url),
    };
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n{head}\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title} – Conspect</title>\n<style>{STYLE}</style>\n</head>\n<body>\n\
         <main><div class=\"card\"><p class=\"brand\">Conspect</p>\
         <p class=\"muted\">Server: {server}</p>\n{body}</div></main>\n</body>\n</html>\n"
    )
}

/// A page that only says why nothing happened.
fn failure(heading: &str, text: &str) -> Parts {
    (
        format!("Error: {heading}"),
        String::new(),
        format!("<h1>{heading}</h1>\n<p>{text}</p>\n"),
    )
}

fn not_usable_page(return_host: &str, url: &str, server_side: bool) -> Parts {
    let (heading, text) = if server_side {
        (
            "Conspect cannot connect apps right now",
            "Nothing was connected. Try again later. If this happens again, ask your \
             administrator.",
        )
    } else {
        (
            "This app sent a request Conspect cannot use",
            "Nothing was connected. Start again from the app. If this happens again, ask your \
             administrator.",
        )
    };
    let (title, head, mut body) = failure(heading, text);
    let _ = write!(
        body,
        "<div class=\"app returning\"><p class=\"label\">Return address</p>\
         <p class=\"back\">{wrapping}</p></div>\n\
         <p class=\"after\">Use this link only if you just started this yourself.</p>\n\
         <a href=\"{url}\" class=\"link\">Return to {host}</a>\n",
        wrapping = wrapping_host(return_host),
        url = escape(url),
        host = escape(return_host),
    );
    (title, head, body)
}

fn hand_back_page(url: &str) -> Parts {
    let url = escape(url);
    (
        "Returning to the app".to_owned(),
        format!("<meta http-equiv=\"refresh\" content=\"0;url={url}\">\n"),
        format!(
            "<h1>Returning to the app</h1>\n<p>If nothing happens, use the link below.</p>\n\
             <a href=\"{url}\" class=\"link\">Return to the app on this computer</a>\n\
             <p class=\"after\">If the link does not work, start again from the app.</p>\n"
        ),
    )
}

/// Who asks, and where the browser goes afterwards.
fn identity(view: &Connect) -> String {
    // What is known about the app, and what a local program could claim to be.
    let (label, app, says, claimed) = match &view.app {
        AppIdentity::Verified {
            host, claimed_name, ..
        } => (
            if view.local {
                "The app says it is from"
            } else {
                "App web address"
            },
            wrapping_host(host),
            format!(
                "<p class=\"muted\">The app calls itself “<bdi>{}</bdi>”. Any app can use any \
                 name.</p>\n",
                escape(claimed_name)
            ),
            escape(host),
        ),
        AppIdentity::Registered { name } => {
            let name = format!("<bdi>{}</bdi>", escape(name));
            (
                "Added by an administrator",
                name.clone(),
                String::new(),
                name,
            )
        }
    };
    let mut out = if view.local {
        let port = view
            .port
            .map_or_else(String::new, |port| format!(", port {port}"));
        format!(
            "<div class=\"app\">\n<p class=\"label\">After this, you go back to</p>\n\
             <p class=\"host\">This computer</p>\n<p class=\"muted\">{address}{port}</p>\n<hr>\n\
             <p class=\"label\">{label}</p>\n<p class=\"back\">{app}</p>\n\
             {says}</div>\n<div class=\"note\"><strong>{WARNING}This goes to an app on this \
             computer</strong>Any program on this computer can claim to be {claimed}.</div>\n",
            address = escape(&view.return_host),
        )
    } else {
        format!(
            "<div class=\"app\">\n<p class=\"label\">{label}</p>\n\
             <p class=\"host\">{app}</p>\n{says}<hr>\n{back}</div>\n",
            back = goes_back(view),
        )
    };
    if let AppIdentity::Verified {
        hosts_differ: true, ..
    } = view.app
    {
        let _ = writeln!(
            out,
            "<div class=\"note\">{WARNING}The address you go back to is different from the \
             app web address. Connect only if you recognise both addresses.</div>"
        );
    }
    out
}

/// Where a browser that leaves this computer goes. My Home Assistant sends it
/// on to an address this server cannot see, so a registered app says so.
fn goes_back(view: &Connect) -> String {
    let registered = matches!(view.app, AppIdentity::Registered { .. });
    if registered && view.return_host == MY_HOME_ASSISTANT_HOST {
        format!(
            "<p>You go back to <strong class=\"nw nwh\">{MY_HOME_ASSISTANT_HOST}</strong>. It \
             opens the Home Assistant address saved in this browser. If you are not sure that \
             address is yours, choose Cancel and check it at \
             <span class=\"nw nwh\">{MY_HOME_ASSISTANT_HOST}</span>.</p>\n"
        )
    } else {
        format!(
            "<p class=\"label\">After this, you go back to</p>\n<p class=\"back\">{}</p>\n",
            wrapping_host(&view.return_host)
        )
    }
}

const NOT_ACCEPTED: &str = "That key was not accepted. Check it and try again.";

const INCOMPLETE: &str = "That is not a complete Conspect key. A Conspect key has a dot in it, \
     such as <span class=\"nw\">admin.&lt;secret&gt;</span>. Do not use the OAuth client secret \
     here.";

/// An error under the key field. `text` is fixed markup, never outside input.
fn error_below(text: &'static str) -> String {
    format!("<p class=\"error below\" id=\"key-error\" role=\"alert\">{WARNING}{text}</p>\n")
}

/// The key, the access choice and the two buttons.
fn form(view: &Connect) -> String {
    let registered = matches!(view.app, AppIdentity::Registered { .. });
    // A wrong key is explained under the field. A view-only key also changes
    // the access choice, so that is explained above it.
    let (above, below) = match view.error {
        None => (String::new(), String::new()),
        Some(KeyError::NotAccepted) => (String::new(), error_below(NOT_ACCEPTED)),
        Some(KeyError::Incomplete) => (
            String::new(),
            error_below(if registered { INCOMPLETE } else { NOT_ACCEPTED }),
        ),
        Some(KeyError::ViewOnly) => (
            format!(
                "<p class=\"error\" id=\"key-error\" role=\"alert\">{WARNING}That key can only \
                 view, so View only is now selected. Paste the key again to connect, or use a key \
                 that can operate.</p>\n"
            ),
            String::new(),
        ),
    };
    // A registered app has a secret of its own, which is easy to paste here.
    let shape = if registered {
        "<p class=\"muted under\" id=\"key-shape\">Use your Conspect key, not the OAuth client \
         secret. It starts with <span class=\"nw\">admin.</span> or another key name and a \
         dot.</p>\n"
    } else {
        ""
    };
    // Read in this order: an error above the field, the hints, an error below.
    let described = [
        (!above.is_empty()).then_some("key-error"),
        Some("key-hint key-limit"),
        registered.then_some("key-shape"),
        (!below.is_empty()).then_some("key-error"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    let invalid = if view.error.is_some() {
        " aria-invalid=\"true\" autofocus"
    } else {
        ""
    };
    let (view_only, operate) = match view.access {
        Access::View => (" checked", ""),
        Access::Operate => ("", " checked"),
    };
    let request = escape(&view.request);
    let (absolute, idle) = (days(view.absolute), days(view.idle));
    format!(
        "<form method=\"post\" action=\"/oauth/authorize\">\n\
         <input type=\"hidden\" name=\"request\" value=\"{request}\">\n\
         <p class=\"consent\">Connect only if you just started this yourself. If someone sent you \
         this link, choose Cancel.</p>\n\
         <label class=\"field\" for=\"key\">Conspect key</label>\n\
         <p class=\"muted\" id=\"key-hint\">The app never receives your key.</p>\n\
         <p class=\"muted\" id=\"key-limit\">The app can never do more than this key allows.</p>\n\
         {above}\
         <input type=\"password\" id=\"key\" name=\"key\" required \
         autocomplete=\"current-password\" spellcheck=\"false\" \
         aria-describedby=\"{described}\"{invalid}>\n\
         {shape}{below}\
         <fieldset>\n<legend>What the app can do</legend>\n\
         <label class=\"choice\"><input type=\"radio\" name=\"access\" value=\"view\"{view_only}>\
         <span><b>View only</b><span class=\"muted\">See sources, layouts, outputs, players and \
         their status. It cannot change anything.</span></span></label>\n\
         <label class=\"choice\"><input type=\"radio\" name=\"access\" value=\"operate\"{operate}>\
         <span><b>Operate</b><strong><span class=\"wi\" aria-hidden=\"true\">\u{26a0}\u{fe0e} </span>\
         Can change what is on air.</strong><span class=\"muted\">The app can start and stop \
         sources, control players, change what outputs show and switch what is on air.</span>\
         </span></label>\n</fieldset>\n\
         <p class=\"lasts\">The app stays connected for up to {absolute} days. If it is not used \
         for {idle} days, it is disconnected sooner. An administrator can disconnect it in \
         Settings.</p>\n\
         <div class=\"actions\">\n\
         <button class=\"btn primary\" type=\"submit\" name=\"action\" value=\"connect\">Connect\
         </button>\n\
         <button class=\"btn\" type=\"submit\" name=\"action\" value=\"cancel\" formnovalidate>\
         Cancel</button>\n</div>\n</form>\n"
    )
}

fn connect_page(view: &Connect) -> Parts {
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
        format!(
            "<h1>Connect an app to this server</h1>\n{}{}",
            identity(view),
            form(view)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verified(host: &str, claimed_name: &str, hosts_differ: bool) -> AppIdentity {
        AppIdentity::Verified {
            host: host.to_owned(),
            claimed_name: claimed_name.to_owned(),
            hosts_differ,
        }
    }

    fn connect() -> Connect {
        Connect {
            request: "id".to_owned(),
            app: verified("app.example", "App", false),
            return_host: "app.example".to_owned(),
            port: None,
            local: false,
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
            app: verified(hostile, hostile, false),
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
                server_side: false,
            },
        );
        assert!(!html.contains("http-equiv") && !html.contains("<form"));
        assert_eq!(html.matches("href=").count(), 1);
        assert!(html.contains("href=\"https://app.example/?a=1&amp;b=&quot;&lt;x&gt;\""));
        assert!(html.contains("&lt;b&gt;.example"));
    }

    #[test]
    fn a_server_cause_is_not_blamed_on_the_app() {
        for (server_side, heading) in [
            (false, "This app sent a request Conspect cannot use"),
            (true, "Conspect cannot connect apps right now"),
        ] {
            let html = render(
                "me.example",
                &View::NotUsable {
                    return_host: "app.example".to_owned(),
                    url: "https://app.example/".to_owned(),
                    server_side,
                },
            );
            assert!(html.contains(&format!("<h1>{heading}</h1>")));
            assert_eq!(html.matches("href=").count(), 1);
            assert!(!html.contains("http-equiv") && !html.contains("<form"));
            let warning = html.find("Use this link only if you just started this yourself.");
            assert!(warning.unwrap() < html.find("href=").unwrap());
        }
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
            app: verified("app.example", "App", true),
            ..connect()
        });
        assert!(html.contains("different from the app web address"));
        assert!(html.contains("Connect only if you recognise both addresses."));
    }

    fn registered(name: &str) -> AppIdentity {
        AppIdentity::Registered {
            name: name.to_owned(),
        }
    }

    #[test]
    fn a_registered_app_is_shown_as_added_and_never_as_verified() {
        let html = page(Connect {
            app: registered("Home <b>Assistant</b>"),
            return_host: "my.home-assistant.io".to_owned(),
            ..connect()
        });
        assert!(html.contains("<p class=\"label\">Added by an administrator</p>"));
        assert!(html.contains("<bdi>Home &lt;b&gt;Assistant&lt;/b&gt;</bdi>"));
        assert!(
            html.contains("You go back to <strong class=\"nw nwh\">my.home-assistant.io</strong>.")
        );
        assert!(html.contains("the Home Assistant address saved in this browser"));
        assert!(html.contains("check it at <span class=\"nw nwh\">my.home-assistant.io</span>"));
        let own = page(Connect {
            app: registered("Home Assistant"),
            return_host: "home.example".to_owned(),
            ..connect()
        });
        assert!(own.contains("After this, you go back to"));
        assert!(own.contains("home.<wbr>example") || own.contains("home.example"));
        assert!(!own.contains("saved in this browser"));
        for html in [html, own] {
            let text = html.to_lowercase();
            for claim in ["verif", "web address", "calls itself", "any name"] {
                assert!(!text.contains(claim), "{claim}");
            }
        }
        // Only a registered app gets the sentence, whatever the host.
        let verified = page(Connect {
            return_host: "my.home-assistant.io".to_owned(),
            ..connect()
        });
        assert!(!verified.contains("saved in this browser"));
        // On this computer the usual warning stays.
        let local = page(Connect {
            app: registered("Tool"),
            return_host: "localhost".to_owned(),
            port: Some(8123),
            local: true,
            ..connect()
        });
        assert!(local.contains("This goes to an app on this computer"));
        assert!(local.contains("can claim to be <bdi>Tool</bdi>"));
        assert!(local.contains("Added by an administrator"));
    }

    #[test]
    fn only_a_registered_app_is_told_what_a_key_is_not() {
        let added = |error| {
            page(Connect {
                app: registered("Home Assistant"),
                error,
                ..connect()
            })
        };
        let html = added(None);
        assert!(html.contains("Use your Conspect key, not the OAuth client secret."));
        assert!(html.contains("aria-describedby=\"key-hint key-limit key-shape\""));
        let html = added(Some(KeyError::Incomplete));
        assert!(html.contains("That is not a complete Conspect key."));
        assert!(html.contains("<span class=\"nw\">admin.&lt;secret&gt;</span>"));
        assert!(html.contains("aria-describedby=\"key-hint key-limit key-shape key-error\""));
        assert!(added(Some(KeyError::NotAccepted)).contains(NOT_ACCEPTED));
        // An app with a metadata document has no client secret.
        for error in [None, Some(KeyError::Incomplete)] {
            let html = page(Connect { error, ..connect() });
            assert!(!html.contains("client secret") && !html.contains("key-shape\""));
            assert_eq!(html.contains(NOT_ACCEPTED), error.is_some());
        }
    }

    #[test]
    fn a_key_error_is_focused_and_described_where_it_is_shown() {
        let html = page(connect());
        assert!(!html.contains("autofocus") && !html.contains("aria-invalid=\"true\" "));
        let field = "<input type=\"password\"";
        for (error, describedby, above) in [
            (KeyError::NotAccepted, "key-hint key-limit key-error", false),
            (KeyError::ViewOnly, "key-error key-hint key-limit", true),
        ] {
            let html = page(Connect {
                error: Some(error),
                ..connect()
            });
            assert!(html.contains("<title>Error: Connect an app – Conspect</title>"));
            assert!(html.contains(&format!("aria-describedby=\"{describedby}\"")));
            assert!(html.contains("aria-invalid=\"true\" autofocus"));
            assert_eq!(
                html.find("id=\"key-error\"").unwrap() < html.find(field).unwrap(),
                above
            );
        }
    }

    #[test]
    fn a_long_host_wraps_after_dots_but_keeps_its_last_label() {
        let html = page(Connect {
            app: verified("a.b.example.com", "App", false),
            ..connect()
        });
        assert!(html.contains("a.<wbr>b.<wbr>example.com"));
    }

    #[test]
    fn every_state_has_one_hashed_style_no_style_attribute_and_its_title() {
        let url = || "https://app.example/".to_owned();
        for (view, title) in [
            (View::Connect(Box::new(connect())), "Connect an app"),
            (View::Expired, "Error: This request has expired"),
            (
                View::Unverified,
                "Error: Conspect could not verify this app",
            ),
            (View::Refused, "Error: This request was not accepted"),
            (
                View::NotUsable {
                    return_host: "app.example".to_owned(),
                    url: url(),
                    server_side: false,
                },
                "Error: This app sent a request Conspect cannot use",
            ),
            (
                View::NotUsable {
                    return_host: "app.example".to_owned(),
                    url: url(),
                    server_side: true,
                },
                "Error: Conspect cannot connect apps right now",
            ),
            (
                View::TooMany {
                    wait: Duration::from_secs(300),
                },
                "Error: Too many attempts",
            ),
            (View::HandBack { url: url() }, "Returning to the app"),
        ] {
            let html = render("me.example", &view);
            assert!(html.contains(&format!("<title>{title} – Conspect</title>")));
            assert_eq!(html.matches("<style>").count(), 1);
            assert!(html.contains(&format!("<style>{STYLE}</style>")));
            assert!(!html.contains(" style=") && !html.contains("<script"));
        }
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
