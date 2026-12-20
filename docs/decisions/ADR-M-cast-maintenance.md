# Maintain a Cast assignment, not a media credential

**Status:** Proposed · R3 · extends ADR-M011, ADR-M013 and ADR-0111.

## Decision

A feed start is one-time unless the operator explicitly chooses **Reconnect automatically**. This is a Class-1 control-plane change: it does not restart Program or change its clock. Browser casts and sender transfers do not silently become durable. A separate browser or scheduled job is not responsible for retrying.

Persist one assignment per selected authority in the boot state directory, independently of the configuration document. The journal contains a stable session ID, origin-qualified owner key ID, address, label, requested feed and, after verified playback, a one-way SHA-256 fingerprint of the accepted media URL. It holds no bearer, media URL, receiver session or access key. Use an atomic replace and owner-only permissions on Unix. Reject unsupported identities (including non-renewable JWTs), scoped keys and explicit output pinning. The maximum is 32 assignments; normal, stricter per-owner and output admission limits still apply. Restoring a grant resolves the current operator, authorizes the feed and output through the normal mint path and rechecks the dial policy. Do not persist or extend the 90 s pending, 60 s idle or 12 h hard grant lifetime.

The control runtime owns reconciliation. Keep filesystem work on the blocking pool and DNS and receiver work away from the stream sweeper and output clock. A stable assignment can outlive a grant; retire the old generation before reusing its ID. The UI lists waiting assignments even without an active grant. A retry reports its reason, attempt, actual delay and deadline; use 5, 10, 20, 40 and then 60 seconds, resetting on confirmed playback. Retry counters are operational state, not durable credentials.

Never infer ownership merely from the Cast application ID. A maintained cold start probes first. A busy display stays busy until free, including after a restart when an earlier receiver app may still be open. A surviving connection also verifies the current media. After restart, only an exact match to the prior media fingerprint on the receiver transport permits a new LOAD without waiting for idle. The old URL cannot be recovered from the saved fingerprint. A missing or ambiguous proof means wait, even when the old app may actually be ours. Cancel through the session, not the temporary stream: remove durable intent before acknowledging Stop, revoke the grant and request a bounded best-effort receiver teardown. Losing network access means receiver teardown cannot be guaranteed.

## Verification and rollback

Scripted Cast channels exercise disconnect, preemption, busy receivers, retry caps and cancellation. A fresh API rig restores persisted state with a new grant, refuses a removed owner and checks cancellation without foreign receiver commands. Browser tests use synthetic endpoints; neither suite constitutes hardware playback proof. Before rolling back to a build that ignores the journal, cancel assignments if they must not return on re-upgrade. Do not restore a stale journal as part of a routine binary rollback.
