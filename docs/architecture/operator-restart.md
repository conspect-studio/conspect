# Operator restart (#542, Class 2)

This is an interruption, not a hot edit. Split the durable handoff from the
management action. The old donor published an unbound flag in the request
handler, before the final save, and resumed even if removal failed. Do not
ship that ordering. The first stage adds no endpoint, stop trigger or UI.

The future administrator-only command should request normal tick-boundary
stop. Only successful teardown **after** a checked final Running persist
may arm a supervisor restart. A plain stop, crash before commit, failed
persist or watchdog exit must never create a handoff. The atomic marker
commit is the point of no return. The supervisor, not the API, starts a new
process. Never infer capture permission from a restart.

For an unbounded `run` only, consume a versioned marker bound to the boot
filename, boot bytes and final active bytes in the private state directory.
The digest detects stale snapshots, not hostile writes to that directory.
Rename to a caller-specific claim before reading. Require successful unlink
and (Unix) directory sync before use. Orphan claims never count. Malformed,
changed or unusable snapshots confer no override. Accept only the bytes
checked, not a second read. Reject local device sources in this override.
Normal configured policy is independent; accepted desired intent and its
last-good recovery still outrank the handoff. Consume even if superseded.
Loaded and watch target remain the boot file. Bounded smoke runs, validation
and preflight must never spend the next real start's handoff. Test concurrent
consumption and surviving live sources and output routes.

## Shutdown receipt

An old, valid active file is not proof of a successful final save. Keep
ordinary shutdown fail-soft. For restart, abort and await the debouncer,
then require the ticket-ordered writer to report an actual successful
write. Move the same unredacted buffer back from the blocking pool (no
extra copy, logging or serialization); the caller consumes it only after
successful teardown. Check the current file against the receipt before
committing, and bind the marker to the receipt, never substitute a later
snapshot. Missing model, failed composition, superseded ticket or failed
write cannot authorize a restart. This is shutdown work, not a frame path.

## Command boundary

Require `MULTIVIEW_SUPERVISED_RESTART=1` on a service whose supervisor
restarts exit 75. Without explicit opt-in never take a service off air.
Only an unscoped administrator may POST `/api/v1/commands/restart`.
Refuse blocked starts, local device sources and an exit already underway.
The handler freezes accepted edits and raises the existing stop signal and
watchdog, never waits on the engine, and returns 202 with an operation ID.
A per-run atomic admission prevents two stops. The server's 202 means
accepted, not successful. Only a clean report and checked final save after
an intentional request can lead to a marker and exit 75. OS stop cancels
pending intent. No control task can re-arm another process. Existing
watchdog bound and fatal status outrank a stalled restart.
