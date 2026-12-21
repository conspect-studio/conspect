# Change audit retention (#525)

For Unix config-file runs, keep a private rolling snapshot under the boot
state directory. This is management history, **not** the accepted-config
commit log or a guarantee that every mutation reached stable storage.
Synthetic runs and platforms without the owner check retain memory only.

Keep the current newest-first read model, scope checks and immediate live
detail. Persist only attribution (actor, action, kind, object ID, timeline
stamp, request receipt where known), never arbitrary JSON resource bodies.
After restart, detail is absent. The existing 10,000 entry limit and a
1 MiB serialized snapshot limit both apply to disk; oldest first eviction.
Refuse an unsafe, corrupt or busy store rather than overwrite evidence.

## Isolation and failure

No engine callbacks or output scheduling changes. Open and restore before
serving, off the async executor. While updating memory, offer bounded
metadata only to one FIFO without waiting. One writer coalesces bursts and
atomically replaces the snapshot with file and directory sync. It never
holds the read model lock. Count failed persistence and queue overflow;
warn without logging identities or payloads. API success is independent of
disk success. A later successful snapshot can recover previously failed
writes still retained by the writer, not an overflowed offer. A crash may
lose the unflushed tail. On orderly listener shutdown wait for prior offers
with a deadline, not for every background state clone to disappear.

Test restart across processes, private modes, caps, fail-closed restore,
failed writes and saturation under a deliberately stalled writer. Rollback
leaves the private snapshot unused by older builds.
