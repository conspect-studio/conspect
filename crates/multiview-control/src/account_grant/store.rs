//! Persisted engine sessions (contract draft 3): a redial with the same
//! session token must work after an engine restart without the backend.
//!
//! Only the SHA-256 digest of each session token is written, never the token,
//! next to the verified claims, the redeemed and revoked grant ids and the
//! ended-token digests (so a revoke survives a restart and a late call still
//! learns `410`). Written atomically (`0600`, unpredictable temp name). A
//! restored session starts detached: its redial grace counts from the restart.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Instant, SystemTime};

use serde::{Deserialize, Serialize};

use super::{
    from_unix, to_unix, EndReason, GrantClaims, GrantOperation, Session, State, MAX_REMEMBERED,
    MAX_SESSIONS,
};

/// The file format version.
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct FileV1 {
    version: u32,
    sessions: Vec<SessionRow>,
    redeemed: Vec<(String, u64)>,
    revoked: Vec<(String, u64, EndReason)>,
    ended: Vec<(String, u64, EndReason)>,
}

#[derive(Serialize, Deserialize)]
struct SessionRow {
    /// Hex SHA-256 of the session token.
    digest: String,
    id: String,
    grant_id: String,
    user: String,
    org: String,
    installation: String,
    object_id: String,
    operations: Vec<GrantOperation>,
    publishing: Option<String>,
    session_ends_at: u64,
}

fn hex(d: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    d.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn unhex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// Serialise the persistent part of `state`.
pub(super) fn encode(state: &State) -> String {
    let file = FileV1 {
        version: VERSION,
        sessions: state
            .sessions
            .iter()
            .map(|(k, s)| SessionRow {
                digest: hex(k),
                id: s.id.clone(),
                grant_id: s.claims.grant_id.clone(),
                user: s.claims.user.clone(),
                org: s.claims.org.clone(),
                installation: s.claims.installation.clone(),
                object_id: s.claims.object_id.clone(),
                operations: s.claims.operations.clone(),
                publishing: s.claims.publishing.clone(),
                session_ends_at: to_unix(s.claims.session_ends_at),
            })
            .collect(),
        redeemed: state
            .redeemed
            .iter()
            .map(|(id, t)| (id.clone(), to_unix(*t)))
            .collect(),
        revoked: state
            .revoked
            .iter()
            .map(|(id, (t, r))| (id.clone(), to_unix(*t), *r))
            .collect(),
        ended: state
            .ended
            .iter()
            .map(|(k, (t, r))| (hex(k), to_unix(*t), *r))
            .collect(),
    };
    serde_json::to_string(&file).unwrap_or_default()
}

/// Restore into `state` from `text`. A malformed file restores nothing (and
/// is reported); bounds are re-applied.
///
/// # Errors
/// The file is not a store of a known version.
pub(super) fn decode_into(state: &mut State, text: &str, now: SystemTime) -> Result<(), String> {
    let file: FileV1 = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if file.version != VERSION {
        return Err(format!("unknown session store version {}", file.version));
    }
    let restarted = Instant::now();
    for row in file.sessions.into_iter().take(MAX_SESSIONS) {
        let Some(key) = unhex(&row.digest) else {
            continue;
        };
        if row.operations.is_empty() {
            continue;
        }
        state.by_id.insert(row.id.clone(), key);
        state.sessions.insert(
            key,
            Session {
                id: row.id,
                claims: GrantClaims {
                    grant_id: row.grant_id,
                    user: row.user,
                    org: row.org,
                    installation: row.installation,
                    object_id: row.object_id,
                    operations: row.operations,
                    publishing: row.publishing,
                    session_ends_at: from_unix(row.session_ends_at),
                },
                closers: Vec::new(),
                detached: Some(restarted),
            },
        );
    }
    let keep = |until: u64| from_unix(until) > now;
    state.redeemed = file
        .redeemed
        .into_iter()
        .filter(|(_, t)| keep(*t))
        .take(MAX_REMEMBERED)
        .map(|(id, t)| (id, from_unix(t)))
        .collect::<HashMap<_, _>>();
    state.revoked = file
        .revoked
        .into_iter()
        .filter(|(_, t, _)| keep(*t))
        .take(MAX_REMEMBERED)
        .map(|(id, t, r)| (id, (from_unix(t), r)))
        .collect();
    state.ended = file
        .ended
        .into_iter()
        .filter(|(_, t, _)| keep(*t))
        .take(MAX_REMEMBERED)
        .filter_map(|(k, t, r)| unhex(&k).map(|k| (k, (from_unix(t), r))))
        .collect();
    Ok(())
}

/// The last good generation beside `path` (decision D1).
pub(super) fn previous(path: &Path) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".prev");
    path.with_file_name(name)
}

/// Write `text` atomically to `path` (`0600`), first keeping the current
/// generation as [`previous`] (only when it still reads as a store, so a
/// damaged file never replaces the last good generation).
///
/// # Errors
/// Any I/O error.
pub(super) fn write(path: &Path, text: &str) -> Result<(), String> {
    if let Ok(current) = std::fs::read_to_string(path) {
        if serde_json::from_str::<FileV1>(&current).is_ok_and(|f| f.version == VERSION) {
            crate::boot_model::write_atomic(&previous(path), &current)
                .map_err(|e| e.to_string())?;
        }
    }
    crate::boot_model::write_atomic(path, text).map_err(|e| e.to_string())
}
