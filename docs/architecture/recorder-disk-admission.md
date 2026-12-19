# Recorder disk admission (REC-7, ADR-0037)

The writer design remains a proposal. This change supplies only a synchronous
sensor adapter and a deterministic decision for each attempted segment open.
It does not attach to the output pipeline, create a writer, schedule polls,
grant permission to arm, or authorize deleting recordings.

Only an off-clock worker may call the blocking telemetry probe. Sample the
destination volume for **each** attempted open, not the process working
directory, an old status poll or an earlier successful open. The engine policy
receives values, not a path, filesystem handle, callback or lock. Keep one
guard per recorder for its lifetime, including retries. Nothing here runs on
the clock, waits on another component, or creates a channel.

Use the unprivileged available bytes, counting reserved blocks as unavailable.
Test the byte floor and percentage independently. Compare integer products in
128 bits: rounding to an integer percent or `f64` can admit a volume across
the boundary. HAL's multi-rung floating-point degradation ladder has cooldown
ticks and actions for live output, so reuse the two-threshold principle, not
its state or its actions. Recovery requires both enough free bytes and usage
at or below the resume watermark. Invalid samples and probe failures latch a
disarm. Only explicit re-arm with fresh, recovered space releases that latch.
No pressure check promises that a subsequent write will succeed.

The off-clock owner feeds pressure and disarm conditions into the fixed-slot
warning owner from REC-11. Preserve active pressure during sensor loss;
do not claim recovery on a failed observation. Dropping a recorder releases
its warning slot. Live integration, ensuring fresh samples at the actual open,
shutdown and isolation under blocked filesystems require the separate R3
[writer review](recorder-writer-design.md).
