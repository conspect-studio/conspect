//! The thin **subprocess** half of the `YouTube` resolver (ADR-0015 §6): discover
//! and spawn `yt-dlp`, capture its output, and hand the JSON to the pure
//! [`super::resolve::parse_info_dict`]. The spawn is a thin shell — all parsing
//! correctness lives in the pure layer.
//!
//! Hardening (ADR-0015 §6): spawned with an **argument vector** (no shell, no
//! interpolation); a **hard timeout** kills a hung process rather than awaiting
//! it (invariant #10); stderr is captured for diagnosis.
//!
//! Player clients (issue #420): no client is pinned. The first attempt uses
//! `yt-dlp`'s own current default clients (they track what `YouTube` serves);
//! only when that attempt fails does one fallback attempt try the explicit
//! [`FALLBACK_PLAYER_CLIENTS`] list. A pinned client went stale on 14 Nov 2026
//! (`web_safari` answered "No video formats found!"), which is why the default
//! comes first. When a `node` binary is found, `--js-runtimes node:<path>` is
//! passed so the `n`-signature can be solved (`yt-dlp` enables only Deno by
//! default); an older `yt-dlp` that rejects the flag is retried without it.
//!
//! Address family (issue #498): [`ResolverConfig::family`] forces `-4` / `-6`,
//! or (`auto`, the default) runs with the system default and repeats an
//! invocation that `YouTube` bot-checked ("confirm you're not a bot") once with
//! `-4`. The family that succeeded is recorded on the [`ResolvedHls`], so the
//! media fetch can be pinned to the family the URL was signed for.
//!
//! Cookies (issue #667): when `YouTube` answers "Sign in to confirm you're not
//! a bot" over every family, only an authorised cookie helps. The operator
//! supplies a Netscape cookie file through the secret store (1Password →
//! a service-user-owned `0600` file, or a systemd credential) and names it in
//! [`COOKIES_FILE_ENV`]; it is passed as `--cookies <path>`. No cookie is ever
//! read from a browser profile, committed, or logged. Without the variable no
//! cookie flag is passed and the bot check is reported as such.

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

use super::{resolve::parse_info_dict, ResolveFamily, ResolvedHls, YoutubeError};

/// The explicit player clients the single fallback attempt asks for when the
/// default-client attempt fails (issue #420). `ios` is deliberately absent: it
/// needs a PO token for live HLS (ADR-0015 §5).
pub const FALLBACK_PLAYER_CLIENTS: &str = "default,web_safari,tv";

/// Upper bound on the bytes kept from one `yt-dlp -J` stdout. A live
/// info-dict is well under 2 MiB; anything larger is refused rather than
/// buffered without bound.
const MAX_STDOUT_BYTES: usize = 16 * 1024 * 1024;

/// Default hard deadline for one `yt-dlp` invocation. A slower/hung process is
/// killed, never awaited (invariant #10).
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The environment variable naming the operator-supplied `YouTube` cookie file
/// (issue #667). Its value is a path, never cookie content.
pub const COOKIES_FILE_ENV: &str = "MULTIVIEW_YOUTUBE_COOKIES_FILE";

/// How a `yt-dlp` invocation is located and bounded.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ResolverConfig {
    /// The `yt-dlp` binary to run — an explicit path, or just `"yt-dlp"` to
    /// resolve it on `PATH`.
    pub yt_dlp_path: String,
    /// Hard per-invocation deadline; on expiry the child is killed. A resolve
    /// runs at most six invocations (default clients and fallback clients,
    /// each possibly repeated once without `--js-runtimes` on an old
    /// `yt-dlp`; under `auto` family the first bot-checked attempt is repeated
    /// once over IPv4, which then also serves the fallback), each under this
    /// deadline.
    pub timeout: Duration,
    /// The JavaScript runtime handed to `yt-dlp` as `--js-runtimes node:<path>`
    /// (an absolute path). `None` passes no runtime flag. [`Self::default`] and
    /// [`Self::new`] fill it from [`find_node`].
    pub js_runtime: Option<String>,
    /// The address family `yt-dlp` resolves over (issue #498). Default
    /// [`ResolveFamily::Auto`]: system default, bot check retried over IPv4.
    pub family: ResolveFamily,
    /// The Netscape cookie file handed to `yt-dlp` as `--cookies <path>`
    /// (issue #667). `None` passes no cookie flag. [`Self::default`] and
    /// [`Self::new`] fill it from [`find_cookies_file`].
    pub cookies_file: Option<std::path::PathBuf>,
}

impl Default for ResolverConfig {
    fn default() -> Self {
        Self {
            yt_dlp_path: "yt-dlp".to_owned(),
            timeout: DEFAULT_TIMEOUT,
            js_runtime: find_node(),
            family: ResolveFamily::Auto,
            cookies_file: find_cookies_file(),
        }
    }
}

impl ResolverConfig {
    /// Build a config for an explicit `yt-dlp` path and per-invocation timeout.
    ///
    /// (`ResolverConfig` is `#[non_exhaustive]`; this constructor lets callers in
    /// other crates build one without a struct literal.)
    #[must_use]
    pub fn new(yt_dlp_path: impl Into<String>, timeout: Duration) -> Self {
        Self {
            yt_dlp_path: yt_dlp_path.into(),
            timeout,
            js_runtime: find_node(),
            family: ResolveFamily::Auto,
            cookies_file: find_cookies_file(),
        }
    }

    /// Replace the cookie file (`None` disables the `--cookies` flag).
    #[must_use]
    pub fn with_cookies_file(mut self, cookies_file: Option<std::path::PathBuf>) -> Self {
        self.cookies_file = cookies_file;
        self
    }

    /// Replace the resolve address family (issue #498).
    #[must_use]
    pub fn with_family(mut self, family: ResolveFamily) -> Self {
        self.family = family;
        self
    }

    /// Replace the JavaScript runtime path (`None` disables the flag).
    #[must_use]
    pub fn with_js_runtime(mut self, js_runtime: Option<String>) -> Self {
        self.js_runtime = js_runtime;
        self
    }
}

/// Find an executable `node` on `PATH`, returning its absolute path. Pure
/// filesystem lookup (no subprocess). `None` when absent.
#[must_use]
pub fn find_node() -> Option<String> {
    find_on_path("node", std::env::var_os("PATH").as_deref())
}

/// The cookie file named by [`COOKIES_FILE_ENV`], when it is an existing
/// regular file. Pure filesystem check; the content is never read here.
#[must_use]
pub fn find_cookies_file() -> Option<std::path::PathBuf> {
    cookies_file_from(std::env::var_os(COOKIES_FILE_ENV).as_deref())
}

/// The pure rule behind [`find_cookies_file`]: a non-empty `value` that names
/// an existing regular file, else `None`. A missing file is logged (path only)
/// so the operator sees why no cookie is used.
#[must_use]
pub fn cookies_file_from(value: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    let value = value.filter(|v| !v.is_empty())?;
    let path = std::path::PathBuf::from(value);
    if std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
        Some(path)
    } else {
        tracing::warn!(
            path = %path.display(),
            "{COOKIES_FILE_ENV} does not name a readable file; resolving YouTube without cookies"
        );
        None
    }
}

/// Find `name` as an executable regular file in the `PATH`-style `path` list.
#[must_use]
pub fn find_on_path(name: &str, path: Option<&std::ffi::OsStr>) -> Option<String> {
    let path = path?;
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
        .and_then(|found| found.to_str().map(str::to_owned))
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// The argument vector of one `yt-dlp -J` attempt (without the program name):
/// `-J --no-warnings [--js-runtimes node:<path>] [--extractor-args
/// youtube:player_client=<clients>] -- <url>`. `url` is always after `--`, so
/// a URL starting with `-` can never be read as an option.
#[must_use]
pub fn resolve_args(
    js_runtime: Option<&str>,
    player_clients: Option<&str>,
    url: &str,
) -> Vec<String> {
    resolve_args_with_family(ResolveFamily::Auto, js_runtime, player_clients, url)
}

/// [`resolve_args`] with the address-family flag of `family` (`-4` / `-6`,
/// none for [`ResolveFamily::Auto`]) right after `--no-warnings`.
#[must_use]
pub fn resolve_args_with_family(
    family: ResolveFamily,
    js_runtime: Option<&str>,
    player_clients: Option<&str>,
    url: &str,
) -> Vec<String> {
    let mut args = vec!["-J".to_owned(), "--no-warnings".to_owned()];
    if let Some(flag) = family.flag() {
        args.push(flag.to_owned());
    }
    if let Some(node) = js_runtime {
        args.push("--js-runtimes".to_owned());
        args.push(format!("node:{node}"));
    }
    if let Some(clients) = player_clients {
        args.push("--extractor-args".to_owned());
        args.push(format!("youtube:player_client={clients}"));
    }
    args.push("--".to_owned());
    args.push(url.to_owned());
    args
}

/// Insert `--cookies <path>` before the `--` URL separator of `args` when a
/// cookie file is configured (issue #667). The path is an argv element, never
/// shell-interpolated.
fn with_cookies(config: &ResolverConfig, mut args: Vec<String>) -> Vec<String> {
    let Some(file) = config.cookies_file.as_ref() else {
        return args;
    };
    let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
    args.splice(
        at..at,
        ["--cookies".to_owned(), file.to_string_lossy().into_owned()],
    );
    args
}

/// Whether a failed `yt-dlp` run rejected the `--js-runtimes` option itself
/// (an older `yt-dlp`), so the attempt is worth repeating without it.
fn rejected_js_runtimes(stderr: &str) -> bool {
    stderr.contains("no such option") && stderr.contains("js-runtimes")
}

/// Whether a failed `yt-dlp` run was `YouTube`'s anti-bot gate ("Sign in to
/// confirm you're not a bot"), which is per client address: the `auto`
/// family repeats such a run over IPv4 (issue #498).
#[must_use]
pub fn is_bot_check(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("not a bot")
}

/// Truncate captured stderr to a bounded length for logging, so a misbehaving
/// `yt-dlp` cannot flood the log. (Secret material is never placed on the
/// command line — cookies are secret-ref only, ADR-M006 — so there is nothing to
/// redact from our own argv; this only bounds size.)
fn bounded_stderr(stderr: &[u8]) -> String {
    bounded_text(&String::from_utf8_lossy(stderr))
}

/// [`bounded_stderr`] over text already decoded.
fn bounded_text(text: &str) -> String {
    const MAX: usize = 2048;
    let trimmed = text.trim();
    match trimmed.char_indices().nth(MAX) {
        Some((byte_idx, _)) => match trimmed.get(..byte_idx) {
            Some(head) => format!("{head}… (truncated)"),
            None => trimmed.to_owned(),
        },
        None => trimmed.to_owned(),
    }
}

/// Probe `yt-dlp --version`, returning the trimmed version string when the binary
/// is present and runnable, or [`YoutubeError::Unavailable`] when it is absent —
/// **never** an error that crashes the engine (mirrors the NDI capability model).
///
/// # Errors
///
/// [`YoutubeError::Unavailable`] when the binary cannot be spawned, times out, or
/// exits non-zero (the capability is simply reported unavailable).
pub async fn probe_version(config: &ResolverConfig) -> Result<String, YoutubeError> {
    // The same capped, deadline-bounded run as `-J` (both pipes drained under
    // byte caps; the child is killed on overflow or timeout).
    let stdout = match run_once(config, &["--version".to_owned()]).await {
        Ok(stdout) => stdout,
        Err(YoutubeError::Resolve(stderr)) => {
            return Err(YoutubeError::Unavailable(format!(
                "yt-dlp --version exited unsuccessfully: {}",
                super::redact_urls(&stderr)
            )))
        }
        Err(YoutubeError::Unavailable(reason)) => {
            return Err(YoutubeError::Unavailable(
                reason.replace("yt-dlp -J", "yt-dlp --version"),
            ))
        }
        Err(other) => return Err(other),
    };
    // A version is one short line; anything else is not a usable yt-dlp.
    let version = stdout.trim();
    if version.is_empty() || version.len() > 64 || version.contains(char::is_control) {
        return Err(YoutubeError::Unavailable(
            "yt-dlp --version produced no usable version".to_owned(),
        ));
    }
    Ok(version.to_owned())
}

/// Read `pipe` to its end, keeping at most `cap` bytes; `Err` once more than
/// `cap` arrive (the caller then kills the child). Never allocates past `cap`.
async fn read_capped<R>(pipe: Option<R>, cap: usize) -> Result<Vec<u8>, ()>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let Some(mut pipe) = pipe else {
        return Ok(Vec::new());
    };
    let mut kept = Vec::new();
    let mut chunk = vec![0_u8; 8192];
    loop {
        let n = pipe.read(&mut chunk).await.map_err(|_| ())?;
        if n == 0 {
            return Ok(kept);
        }
        if kept.len().saturating_add(n) > cap {
            return Err(());
        }
        kept.extend_from_slice(chunk.get(..n).unwrap_or_default());
    }
}

/// Upper bound on the stderr bytes read from one `yt-dlp` run; only the
/// first [`bounded_stderr`] characters are kept for the message.
const MAX_STDERR_BYTES: usize = 256 * 1024;

/// One `yt-dlp -J` run: `Ok(stdout)` on success, else the classified error
/// ([`YoutubeError::Unavailable`] for spawn failure/timeout,
/// [`YoutubeError::Resolve`] carrying bounded stderr for a non-zero exit or
/// an over-limit output). Both pipes are drained concurrently under byte caps
/// while the child runs, so memory stays bounded; an overflow on one pipe
/// stops keeping its bytes, and the run ends when the other pipe closes or at
/// the deadline, whichever is first. On overflow, timeout or cancellation the
/// child is killed (`kill_on_drop`) and reaped by tokio.
async fn run_once(config: &ResolverConfig, args: &[String]) -> Result<String, YoutubeError> {
    let mut child = Command::new(&config.yt_dlp_path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| YoutubeError::Unavailable(e.to_string()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // One deadline over draining both pipes AND reaping the child.
    let run = async {
        let (out, err) = tokio::join!(
            read_capped(stdout, MAX_STDOUT_BYTES),
            read_capped(stderr, MAX_STDERR_BYTES)
        );
        let (Ok(out), Ok(err)) = (out, err) else {
            return Err(YoutubeError::Resolve(format!(
                "yt-dlp -J output exceeded {MAX_STDOUT_BYTES} bytes"
            )));
        };
        let status = child
            .wait()
            .await
            .map_err(|e| YoutubeError::Unavailable(e.to_string()))?;
        Ok((status, out, err))
    };
    // On timeout or overflow `run` is dropped, and with it `child`, which
    // kills the process (`kill_on_drop`).
    let (status, out, err) = timeout(config.timeout, run)
        .await
        .map_err(|_| YoutubeError::Unavailable("yt-dlp -J timed out".to_owned()))??;
    if !status.success() {
        return Err(YoutubeError::Resolve(bounded_stderr(&err)));
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// One attempt with a given client list, retrying once without
/// `--js-runtimes` when this `yt-dlp` does not know that option.
async fn attempt_over(
    config: &ResolverConfig,
    family: ResolveFamily,
    clients: Option<&str>,
    url: &str,
) -> Result<ResolvedHls, YoutubeError> {
    let js = config.js_runtime.as_deref();
    let args = |js| with_cookies(config, resolve_args_with_family(family, js, clients, url));
    let first = run_once(config, &args(js)).await;
    let json = match first {
        Err(YoutubeError::Resolve(stderr)) if js.is_some() && rejected_js_runtimes(&stderr) => {
            run_once(config, &args(None)).await?
        }
        other => other?,
    };
    Ok(parse_info_dict(&json)?.with_resolved_over(family))
}

/// One attempt with a given client list over `*family`. Under
/// [`ResolveFamily::Auto`] a bot-checked run is repeated once over IPv4, and
/// `*family` becomes [`ResolveFamily::V4`] so later attempts of this resolve
/// skip the address `YouTube` refused.
async fn attempt(
    config: &ResolverConfig,
    family: &mut ResolveFamily,
    clients: Option<&str>,
    url: &str,
) -> Result<ResolvedHls, YoutubeError> {
    match attempt_over(config, *family, clients, url).await {
        Err(YoutubeError::Resolve(stderr))
            if *family == ResolveFamily::Auto && is_bot_check(&stderr) =>
        {
            tracing::info!(
                "yt-dlp was bot-checked over the default address family; retrying over IPv4"
            );
            *family = ResolveFamily::V4;
            attempt_over(config, ResolveFamily::V4, clients, url).await
        }
        other => other,
    }
}

/// Resolve a `YouTube` watch/live URL to a live HLS master by spawning
/// `yt-dlp -J` and parsing its info-dict.
///
/// Attempt 1 uses `yt-dlp`'s default player clients. When it fails with an
/// extraction error or no HLS master, attempt 2 asks for
/// [`FALLBACK_PLAYER_CLIENTS`]. A spawn failure/timeout (binary missing or
/// hung) and a "not live" classification are final: another client cannot
/// fix either. Each invocation is bounded by [`ResolverConfig::timeout`]; a
/// hung process is killed. `--live-from-start` is deliberately **not** passed
/// (we tail the live edge). `url` is a single argument after `--` with no
/// shell interpolation. When both attempts fail the error names both reasons.
///
/// Address family (issue #498): see [`ResolverConfig::family`]. Under `auto` a
/// bot-checked invocation is repeated once with `-4` (so a resolve runs at most
/// twice as many invocations), and the returned [`ResolvedHls::resolved_over`]
/// names the family that succeeded.
///
/// # Errors
///
/// - [`YoutubeError::Unavailable`] if `yt-dlp` cannot be spawned or times out.
/// - [`YoutubeError::Resolve`] if every attempt exits non-zero.
/// - the [`parse_info_dict`] errors ([`YoutubeError::Json`] /
///   [`YoutubeError::NotLive`] / [`YoutubeError::NoHlsMaster`]) on its output.
pub async fn resolve(config: &ResolverConfig, url: &str) -> Result<ResolvedHls, YoutubeError> {
    let mut family = config.family;
    let first = match attempt(config, &mut family, None, url).await {
        Ok(resolved) => return Ok(resolved),
        Err(e @ (YoutubeError::Unavailable(_) | YoutubeError::NotLive(_))) => return Err(e),
        Err(e) => e,
    };
    match attempt(config, &mut family, Some(FALLBACK_PLAYER_CLIENTS), url).await {
        Ok(resolved) => Ok(resolved),
        Err(YoutubeError::Resolve(second)) => {
            let first = match first {
                YoutubeError::Resolve(text) => text,
                other => other.to_string(),
            };
            Err(YoutubeError::Resolve(bounded_text(&format!(
                "{first} | fallback clients ({FALLBACK_PLAYER_CLIENTS}): {second}"
            ))))
        }
        Err(other) => Err(other),
    }
}
