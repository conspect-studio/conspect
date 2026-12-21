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
